# SPDX-License-Identifier: MIT
"""Shared writer for local, SSH and standalone offline native migrations."""
import base64
import datetime as dt
import hashlib
import json
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import uuid
from contextlib import ExitStack, closing, contextmanager
from pathlib import Path

UUID_RE = re.compile(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$", re.I)
REQUIRED_TABLES = {"trajectory_meta", "steps", "gen_metadata", "executor_metadata", "trajectory_metadata_blob"}


def sha256_file(p):
    if not p or not os.path.isfile(p):
        return ""
    h = hashlib.sha256()
    with open(p, "rb") as f:
        while True:
            b = f.read(65536)
            if not b:
                break
            h.update(b)
    return h.hexdigest()


def fsync_file(p):
    with open(p, "r+b") as f:
        os.fsync(f.fileno())


def fsync_dir(p):
    if os.name == "nt":
        return
    try:
        fd = os.open(os.path.dirname(p) or ".", os.O_RDONLY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)
    except OSError:
        pass


def write_json_atomic(p, obj):
    os.makedirs(os.path.dirname(p), exist_ok=True)
    tmp = f"{p}.agy_tmp_{os.getpid()}_{uuid.uuid4().hex[:6]}"
    data = json.dumps(obj, ensure_ascii=False, indent=2).encode("utf-8")
    with open(tmp, "wb") as f:
        f.write(data)
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, p)
    fsync_dir(p)


def copy_file_atomic(src, dst):
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    tmp = f"{dst}.agy_tmp_{os.getpid()}_{uuid.uuid4().hex[:6]}"
    try:
        shutil.copy2(src, tmp)
        fsync_file(tmp)
        os.replace(tmp, dst)
        fsync_dir(dst)
    except Exception:
        if os.path.exists(tmp):
            try:
                os.remove(tmp)
            except OSError:
                pass
        raise


def pid_alive_strict(pid):
    try:
        p = int(pid)
        if p <= 0:
            return False
        if os.name == "nt":
            out = subprocess.check_output(["tasklist", "/FI", f"PID eq {p}", "/NH"], text=True, errors="replace", stderr=subprocess.DEVNULL, timeout=5)
            return re.search(rf"\b{p}\b", out) is not None
        os.kill(p, 0)
        return True
    except ProcessLookupError:
        return False
    except Exception:
        return True


def acquire_lock(root, op_name="offline_apply"):
    os.makedirs(root, exist_ok=True)
    lp = os.path.join(root, ".agy_session_sync.lock")
    rp = lp + ".reclaim"
    payload = json.dumps({"pid": os.getpid(), "op": op_name, "started_at": dt.datetime.now(dt.timezone.utc).isoformat()})
    for _ in range(3):
        try:
            fd = os.open(lp, os.O_CREAT | os.O_EXCL | os.O_RDWR, 0o600)
            try:
                os.write(fd, payload.encode("utf-8"))
                os.fsync(fd)
            finally:
                os.close(fd)
            return lp
        except FileExistsError:
            try:
                existing_pid = int(json.load(open(lp, encoding="utf-8")).get("pid") or 0)
            except Exception:
                raise RuntimeError("迁移锁文件损坏或不可读，拒绝并发执行。")
            if not existing_pid or pid_alive_strict(existing_pid):
                raise RuntimeError(f"另一项原生迁移或回滚正在进行（pid={existing_pid}）。")
            try:
                rfd = os.open(rp, os.O_CREAT | os.O_EXCL | os.O_RDWR, 0o600)
                try:
                    recheck = int(json.load(open(lp, encoding="utf-8")).get("pid") or 0)
                    if recheck and not pid_alive_strict(recheck):
                        os.remove(lp)
                    else:
                        raise RuntimeError("另一项原生迁移正在恢复锁。")
                finally:
                    os.close(rfd)
                    try:
                        os.remove(rp)
                    except OSError:
                        pass
            except FileExistsError:
                raise RuntimeError("另一项原生迁移正在处理锁。")
    raise RuntimeError("无法获取迁移独占锁。")


def release_lock(lp):
    try:
        if lp and os.path.isfile(lp):
            cur = json.load(open(lp, encoding="utf-8"))
            if int(cur.get("pid") or 0) == os.getpid():
                os.remove(lp)
    except Exception:
        pass


def check_files_exclusive(paths):
    existing = [p for p in paths if p and os.path.isfile(p)]
    if not existing:
        return True, ""
    if os.name == "nt":
        import ctypes
        k = ctypes.windll.kernel32
        k.CreateFileW.restype = ctypes.c_void_p
        k.CloseHandle.argtypes = [ctypes.c_void_p]
        INVALID = ctypes.c_void_p(-1).value
        for p in existing:
            h = k.CreateFileW(p, 0xC0000000, 0, None, 3, 0x80, None)
            if h == INVALID or h is None:
                return False, f"目标文件仍被占用（share-none code={k.GetLastError()}）：{p}"
            k.CloseHandle(h)
        return True, ""
    else:
        import fcntl
        my_pid = str(os.getpid())
        targets = {os.path.realpath(p): p for p in existing}
        if os.path.isdir("/proc"):
            for pid in os.listdir("/proc"):
                if not pid.isdigit() or pid == my_pid:
                    continue
                fdd = f"/proc/{pid}/fd"
                if not os.path.isdir(fdd):
                    continue
                try:
                    for fn in os.listdir(fdd):
                        try:
                            t = os.path.realpath(os.readlink(os.path.join(fdd, fn)))
                            if t in targets:
                                return False, f"目标文件被 pid={pid} 持有：{targets[t]}"
                        except OSError:
                            pass
                except OSError:
                    pass
        for p in existing:
            try:
                with open(p, "r+b") as f:
                    fcntl.flock(f.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError:
                return False, f"目标文件 flock 独占检查失败：{p}"
        return True, ""


def check_stopped(root):
    daemon_dir = os.path.join(root, "daemon")
    if os.path.isdir(daemon_dir):
        for fn in os.listdir(daemon_dir):
            if not fn.endswith(".json"):
                continue
            try:
                pid = int(json.load(open(os.path.join(daemon_dir, fn), encoding="utf-8")).get("pid") or 0)
                if pid > 0 and pid_alive_strict(pid):
                    return False, f"daemon {fn} (pid={pid}) 仍在运行"
            except (OSError, ValueError, AttributeError):
                return False, "无法确认后台服务状态"
    try:
        if os.name == "nt":
            for img in ("Antigravity.exe", "language_server.exe"):
                out = subprocess.check_output(["tasklist", "/FI", f"IMAGENAME eq {img}", "/NH"], text=True, errors="replace", stderr=subprocess.DEVNULL, timeout=5)
                if img.lower() in out.lower():
                    return False, f"{img} 仍在运行"
        else:
            out = subprocess.check_output(["ps", "-eo", "comm="], text=True, errors="replace", stderr=subprocess.DEVNULL, timeout=5)
            if re.search(r"^(?:.*/)?(antigravity|language_server[^/\n]*|agy-hub)$", out, re.I | re.M):
                return False, "Antigravity 或 language_server 仍在运行"
    except Exception:
        return False, "无法确认目标客户端已完全退出"
    return True, ""


def verify_db(db_path, expected_cid):
    if not os.path.isfile(db_path):
        raise RuntimeError("缺少待导入的 conversation.db")
    con = sqlite3.connect(Path(db_path).resolve().as_uri() + "?mode=ro", uri=True, timeout=5)
    try:
        ic = con.execute("PRAGMA integrity_check").fetchone()
        if not ic or str(ic[0]).lower() != "ok":
            raise RuntimeError("PRAGMA integrity_check 未通过")
        tables = {r[0] for r in con.execute("SELECT name FROM sqlite_master WHERE type='table'").fetchall()}
        missing = sorted(REQUIRED_TABLES - tables)
        if missing:
            raise RuntimeError("缺少必要表：" + ", ".join(missing))
        row = con.execute("SELECT cascade_id FROM trajectory_meta LIMIT 1").fetchone()
        if not row or str(row[0]).strip().lower() != expected_cid:
            raise RuntimeError("数据库 cascade_id 与预期会话 ID 不一致")
    finally:
        con.close()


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


def split_proto(data, cid):
    other, matched = [], []
    for fn, wt, val, raw in _pb_parse(data):
        is_target = fn == 1 and wt == 2 and any(
            key == 1 and wire == 2 and value.lower() == cid.encode("ascii")
            for key, wire, value, _ in _pb_parse(val)
        )
        (matched if is_target else other).append(raw)
    return b"".join(other), b"".join(matched)


def _merge_proto_cache(proto_path, cid, raw_summary):
    current = Path(proto_path).read_bytes() if os.path.isfile(proto_path) else b""
    other, _ = split_proto(current, cid)
    entry = _pb_enc_bytes(1, cid.encode("utf-8")) + _pb_enc_bytes(2, raw_summary)
    write_proto(proto_path, other + _pb_enc_bytes(1, entry))


def restore_proto(dst, cid, backup):
    # A failed parse may have left the original cache unchanged. Never
    # rewrite unrelated entries, including ones added since a crash.
    current = dst.read_bytes() if dst.exists() else b""
    original = backup.read_bytes() if backup else b""
    if current == original and dst.exists() == bool(backup):
        return
    other, _ = split_proto(current, cid)
    _, previous = split_proto(original, cid)
    if not other and not previous and not backup:
        if dst.exists():
            dst.unlink()
            fsync_dir(dst)
    else:
        write_proto(dst, other + previous)


def write_proto(proto_path, data):
    os.makedirs(os.path.dirname(proto_path), exist_ok=True)
    tmp = f"{proto_path}.agy_tmp_{os.getpid()}"
    with open(tmp, "wb") as f:
        f.write(data)
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, proto_path)
    fsync_dir(proto_path)


class Busy(RuntimeError):
    """No permission to write; keep the staged package for a later attempt."""


class TargetChanged(RuntimeError):
    pass


def require_stopped(root):
    stopped, reason = check_stopped(root)
    if not stopped:
        raise Busy(reason)


@contextmanager
def migration_lock(root):
    if os.name == "nt":
        try:
            lp = acquire_lock(root)
        except (OSError, RuntimeError) as exc:
            raise Busy(str(exc)) from exc
        try:
            yield
        finally:
            release_lock(lp)
    else:
        import fcntl
        with open(root / ".agy_session_sync.lock", "a+b") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError as exc:
                raise Busy("另一项原生迁移或回滚正在进行") from exc
            yield


def read_json(path):
    return json.loads(Path(path).read_text(encoding="utf-8"))


def target_paths(root, cid):
    return root / "conversations" / (cid + ".db"), root / "conversation_summaries.db"


def workspace_dir(root, cid, scope):
    if scope == "remote":
        return root / "imported_sessions" / cid / "workspace_docs"
    if not re.fullmatch(r"[0-9a-f]{16}", scope):
        raise RuntimeError("工作区文档目标无效")
    return root / "synced_from_remote" / f"{scope}_{cid}" / "generated_docs"


def staged_files(stage, root, cid, workspace):
    ann = stage / "annotation.pbtxt"
    if ann.is_file():
        yield ann, root / "annotations" / (cid + ".pbtxt")
    for name, target in (("brain", root / "brain" / cid), ("workspace_docs", workspace)):
        folder = stage / name
        for src in sorted(folder.rglob("*")):
            dst = target / src.relative_to(folder)
            if src.resolve() != src or dst.resolve() != dst:
                raise RuntimeError("暂存或目标路径包含符号链接")
            if src.is_file():
                yield src, dst


def compute_target_snapshot(root, cid, files, has_proto):
    root = Path(root)
    db, summary = target_paths(root, cid)
    result = {
        "db_existed": db.is_file(),
        "db_sha256": sha256_file(db),
        "wal_sha256": sha256_file(str(db) + "-wal"),
        "ann_sha256": sha256_file(root / "annotations" / (cid + ".pbtxt")),
        "sum_row_sha256": "",
    }
    # The transient SHM index is not conversation content. Use the same SQLite
    # row representation for staging and revalidation on every platform.
    if summary.is_file():
        try:
            with closing(sqlite3.connect(summary.as_uri() + "?mode=ro", uri=True, timeout=0)) as con:
                row = con.execute("SELECT * FROM conversation_summaries WHERE conversation_id=?", (cid,)).fetchone()
                if row:
                    data = json.dumps(row, default=lambda b: {"blob": base64.b64encode(b).decode("ascii")})
                    result["sum_row_sha256"] = hashlib.sha256(data.encode()).hexdigest()
        except sqlite3.Error:
            result["sum_row_sha256"] = "unreadable"
    result["files"] = {p.relative_to(root).as_posix(): sha256_file(p)
                       for _, p in files if p.parent != root / "annotations"}
    if has_proto:
        result["proto"] = sha256_file(root / "agyhub_summaries_proto.pb")
    return result


def db_revision(paths):
    # On POSIX closing a second file descriptor can drop SQLite's process
    # locks. Only stat the live files once SQLite has opened them.
    result = []
    for db in paths:
        for p in (db, Path(str(db) + "-wal")):
            try:
                s = p.stat()
                if s.st_size:
                    result.append((p, s.st_dev, s.st_ino, s.st_size, s.st_mtime_ns))
            except FileNotFoundError:
                continue
    return result


def open_databases(stack, paths):
    # Keep the same SQLite connections for backup, write and undo. A probe
    # followed by rename would leave a race and bypass SQLite's own locks.
    held = {}
    for p in paths:
        if not p.is_file():
            continue
        try:
            db = stack.enter_context(closing(sqlite3.connect(
                p.as_uri() + "?mode=rw", uri=True, timeout=0, isolation_level=None)))
            if db.execute("PRAGMA locking_mode=EXCLUSIVE").fetchone()[0] != "exclusive":
                raise Busy("无法保持 SQLite 独占锁")
            db.execute("BEGIN EXCLUSIVE")
            db.execute("COMMIT")
            held[p] = db
        except sqlite3.Error as exc:
            raise Busy(f"无法独占数据库 {p.name}，请关闭其他客户端") from exc
    return held


def check_access(paths):
    files = []
    for p in paths:
        files.append(str(p))
        if p.suffix == ".db":
            files.extend([str(p) + "-wal", str(p) + "-shm"])
    ok, reason = check_files_exclusive(files)
    if not ok:
        raise Busy(reason)


def sqlite_copy(src, dst):
    def progress(status, remaining, total):
        if status in (5, 6):  # SQLITE_BUSY or SQLITE_LOCKED; never retry indefinitely.
            raise Busy("数据库正在使用中，无法复制")
    src.backup(dst, progress=progress)
    if dst.execute("PRAGMA integrity_check").fetchone() != ("ok",):
        raise RuntimeError("SQLite 复制后完整性检查失败")


def backup_entry(root, folder, dst, held):
    exists = dst.is_file()
    backup = folder / dst.relative_to(root)
    if exists:
        backup.parent.mkdir(parents=True, exist_ok=True)
        if dst in held:
            # The online backup includes all committed WAL frames. Never attach
            # somebody else's WAL/SHM to the backup or replace a live inode.
            with closing(sqlite3.connect(backup)) as out:
                sqlite_copy(held[dst], out)
        else:
            shutil.copyfile(dst, backup)
        fsync_file(backup)
        fsync_dir(backup)
    return {"dst": str(dst), "backup": str(backup) if exists else "",
            "existed": exists, "orig_sha256": sha256_file(backup), "state": "pending"}


def upsert_summary(db, data, cid):
    row = dict(data["row"])
    row["conversation_id"] = cid
    if data.get("raw_summary_b64"):
        row["raw_summary"] = base64.b64decode(data["raw_summary_b64"], validate=True)
    cols = [r[1] for r in db.execute("PRAGMA table_info(conversation_summaries)") if r[1] in row]
    names = ['"' + c.replace('"', '""') + '"' for c in cols]
    updates = [f"{n}=excluded.{n}" for n, c in zip(names, cols) if c != "conversation_id"]
    if not updates or "conversation_id" not in cols:
        raise RuntimeError("摘要库表结构不兼容")
    db.execute(f"INSERT INTO conversation_summaries ({','.join(names)}) VALUES ({','.join('?' for _ in cols)}) "
               f"ON CONFLICT(conversation_id) DO UPDATE SET {','.join(updates)}", [row[c] for c in cols])


def restore_summary(saved, live, cid):
    # Other sessions can change between a crash and a later recovery.
    cur = saved.execute("SELECT * FROM conversation_summaries WHERE conversation_id=?", (cid,))
    row = cur.fetchone()
    if row is None:
        live.execute("DELETE FROM conversation_summaries WHERE conversation_id=?", (cid,))
    else:
        upsert_summary(live, {"row": dict(zip((d[0] for d in cur.description), row))}, cid)


def validate_journal(root, jp, journal):
    cid = journal["conversation_id"]
    if not UUID_RE.fullmatch(cid) or jp.resolve().parent.parent != (root / "sync_backups").resolve():
        raise RuntimeError("恢复日志不属于当前目标")
    db, summary = target_paths(root, cid)
    allowed = {db, summary, root / "agyhub_summaries_proto.pb", root / "annotations" / (cid + ".pbtxt")}
    brain = root / "brain" / cid
    destinations = [brain]
    if "workspace_scope" in journal:
        destinations.append(workspace_dir(root, cid, journal["workspace_scope"]))
    if journal.get("version") == 2:
        allowed.update([Path(str(db) + "-wal"), Path(str(db) + "-shm")])
    for item in journal["entries"]:
        # Older journals can use a different spelling of the same root
        # (e.g. /var and /private/var). Never follow aliases below that root.
        dst = Path(item["dst"])
        if root not in dst.parents:
            for ancestor in dst.parents:
                if ancestor.resolve() == root:
                    dst = root / dst.relative_to(ancestor)
                    item["dst"] = str(dst)
                    break
        if dst not in allowed and not any(folder in dst.parents for folder in destinations):
            raise RuntimeError("恢复目标不属于当前会话")
        if dst.resolve() != dst or (item["backup"] and jp.parent not in Path(item["backup"]).resolve().parents):
            raise RuntimeError("恢复路径越界")


def restore(root, jp, journal, held):
    failures = []
    primary, summary = target_paths(root, journal["conversation_id"])
    for item in reversed(journal["entries"]):
        if item.get("state") not in ("intent", "done") and not item.get("applied"):
            continue
        dst = Path(item["dst"])
        try:
            require_stopped(root)
            backup = None
            if item["existed"]:
                backup = Path(item["backup"])
                if not backup.is_file() or sha256_file(backup) != item["orig_sha256"]:
                    raise RuntimeError("缺失或损坏的备份：" + dst.name)
            if dst == root / "agyhub_summaries_proto.pb":
                restore_proto(dst, journal["conversation_id"], backup)
            elif item["existed"]:
                if dst in (primary, summary):
                    if dst not in held:
                        raise RuntimeError("目标数据库缺失，需手动恢复")
                    with closing(sqlite3.connect(backup.as_uri() + "?mode=ro&immutable=1", uri=True)) as saved:
                        if dst == summary:
                            restore_summary(saved, held[dst], journal["conversation_id"])
                        else:
                            sqlite_copy(saved, held[dst])
                elif str(dst) not in (str(primary) + "-wal", str(primary) + "-shm"):
                    copy_file_atomic(backup, dst)
            elif dst.exists():
                if dst == primary:
                    # A failed no-clobber publication must never remove a competing file.
                    identity = [dst.stat().st_dev, dst.stat().st_ino]
                    if identity == item.get("new_identity"):
                        if sha256_file(dst) != item["new_sha256"] or Path(str(dst) + "-wal").exists():
                            raise RuntimeError("新会话已变化，拒绝自动删除")
                        dst.unlink()
                    elif "new_identity" not in item:
                        raise RuntimeError("无法核对新会话身份")
                elif dst not in (Path(str(primary) + "-wal"), Path(str(primary) + "-shm")):
                    dst.unlink()
                fsync_dir(dst)
            item.update(state="rolled_back", applied=False)
            write_json_atomic(jp, journal)
        except Exception as exc:
            failures.append(str(exc))
            break
    journal.update(status="rollback_failed" if failures else "rolled_back", rollback_errors=failures)
    write_json_atomic(jp, journal)
    if failures:
        raise RuntimeError("回滚失败：" + failures[0])


def recover(root, jp):
    with migration_lock(root), ExitStack() as stack:
        require_stopped(root)
        journal = read_json(jp)
        validate_journal(root, jp, journal)
        if journal.get("status") not in ("in_progress", "rollback_failed", "committed"):
            raise RuntimeError("恢复日志状态无效")
        targets = [Path(e["dst"]) for e in journal["entries"]]
        check_access(targets)
        dbs = target_paths(root, journal["conversation_id"])
        held = open_databases(stack, [Path(e["dst"]) for e in journal["entries"]
                                      if e["existed"] and Path(e["dst"]) in dbs])
        restore(root, jp, journal, held)
        return {"ok": True, "status": journal["status"], "conversationId": journal["conversation_id"]}


def check_pending(root):
    for path in (root / "sync_backups").glob("*/journal.json"):
        try:
            status = read_json(path)["status"]
        except (ValueError, OSError, KeyError) as exc:
            raise Busy("无法读取上次迁移日志，请先检查备份") from exc
        if status in ("in_progress", "rollback_failed"):
            raise Busy("检测到未完成迁移，请先执行回滚恢复")


def apply(root, stage, cid, confirm_changed=False):
    source = stage / "conversation_patched.db"
    verify_db(source, cid)
    with migration_lock(root), ExitStack() as stack:
        check_pending(root)
        require_stopped(root)
        state = read_json(stage / "stage_state.json")
        if state["conversation_id"] != cid:
            raise RuntimeError("暂存会话 ID 不一致")
        if state.get("consumed"):
            raise TargetChanged("此暂存包已使用，请重新导入")
        db, summary = target_paths(root, cid)
        proto = root / "agyhub_summaries_proto.pb"
        scope = state["workspace_scope"]
        workspace = workspace_dir(root, cid, scope)
        files = list(staged_files(stage, root, cid, workspace))
        proto_src = stage / "summary_effective.pb"
        target_files = [dst for _, dst in files] + ([proto] if proto_src.exists() else [])
        if any(p.resolve() != p for p in [db, summary, *target_files]):
            raise Busy("目标路径包含符号链接，无法安全写入")
        check_access([db, summary, *target_files])
        before_lock = db_revision((db, summary))
        current = compute_target_snapshot(root, cid, files, proto_src.is_file())
        if current["sum_row_sha256"] == "unreadable":
            raise Busy("无法读取目标摘要库")
        if (current["db_existed"] or current["sum_row_sha256"] or current["ann_sha256"]
                or any(current["files"].values())) and state["allow_overwrite"] is not True:
            raise TargetChanged("已存在相同会话 ID，需重新授权覆盖并再次导入")
        if not confirm_changed and state["staged_target_snapshot"] != current:
            raise TargetChanged("目标会话在暂存后已变化，请核对后使用 --confirm-target-changed")
        held = open_databases(stack, (db, summary))
        if (db in held) != current["db_existed"] or db_revision((db, summary)) != before_lock:
            raise TargetChanged("获取独占锁期间目标已变化，请重新导入")
        if db not in held and any(Path(str(db) + suffix).exists() for suffix in ("-wal", "-shm", "-journal")):
            raise Busy("目标存在孤立的 SQLite 日志，请先恢复数据库")
        folder = root / "sync_backups" / (cid[:8] + "_" + uuid.uuid4().hex)
        folder.mkdir(parents=True, mode=0o700)
        jp = folder / "journal.json"
        entries = {}
        for dst in [db, *target_files, *([summary] if summary in held else [])]:
            if dst == db and db not in held:
                candidate = folder / "new.db"
                copy_file_atomic(source, candidate)
                entries[db] = {"dst": str(db), "backup": "", "existed": False, "state": "pending",
                               "new_sha256": sha256_file(candidate),
                               "new_identity": [candidate.stat().st_dev, candidate.stat().st_ino]}
            else:
                entries[dst] = backup_entry(root, folder, dst, held)
        journal = {"version": 3, "status": "in_progress", "conversation_id": cid, "workspace_scope": scope,
                   "created_at": dt.datetime.now(dt.timezone.utc).isoformat(), "entries": list(entries.values())}
        write_json_atomic(jp, journal)
        fsync_dir(folder)

        @contextmanager
        def changing(dst):
            require_stopped(root)
            entries[dst]["state"] = "intent"
            write_json_atomic(jp, journal)
            yield
            entries[dst]["state"] = "done"
            write_json_atomic(jp, journal)

        try:
            state["consumed"] = True
            write_json_atomic(stage / "stage_state.json", state)
            if db in held:
                with changing(db), closing(sqlite3.connect(source.as_uri() + "?mode=ro", uri=True)) as incoming:
                    sqlite_copy(incoming, held[db])
            for src, dst in files:
                with changing(dst):
                    copy_file_atomic(src, dst)
            if summary in held:
                with changing(summary):
                    upsert_summary(held[summary], read_json(stage / "summary_effective.json"), cid)
            if proto_src.is_file():
                with changing(proto):
                    _merge_proto_cache(str(proto), cid, proto_src.read_bytes())
            if db not in held:
                # Publish only after all related writes; link cannot overwrite an existing ID.
                with changing(db):
                    db.parent.mkdir(parents=True, exist_ok=True)
                    os.link(candidate, db)
                    fsync_dir(db)
                    candidate.unlink()
            journal["status"] = "committed"
            write_json_atomic(jp, journal)
        except Exception as exc:
            journal["status"] = "in_progress"
            try:
                require_stopped(root)
            except Busy as restarted:
                raise RuntimeError(f"客户端已重新启动，退出后请执行 --rollback {jp}") from restarted
            restore(root, jp, journal, held)
            raise RuntimeError(f"写入失败，已自动完整回滚：{exc}") from exc
        return {"committed": True, "staged_only": False, "target_existed": db in held,
                "backup_dir": str(folder), "journal_path": str(jp), "proto_updated": proto_src.is_file()}


def stage_import(root, stage, cid, allow_overwrite, target_key, stage_only=False, local_pull=False):
    if not UUID_RE.fullmatch(cid) or read_json(stage / "native_manifest.json")["conversation_id"].lower() != cid:
        raise RuntimeError("暂存会话 ID 不一致")
    scope = hashlib.sha256(target_key.encode()).hexdigest()[:16] if local_pull else "remote"
    workspace = workspace_dir(root, cid, scope)
    files = list(staged_files(stage, root, cid, workspace))
    docs = sum(workspace in dst.parents for _, dst in files)
    snap = compute_target_snapshot(root, cid, files, (stage / "summary_effective.pb").is_file())
    if snap["db_existed"] and not allow_overwrite:
        raise RuntimeError("已存在相同会话 ID，需先确认覆盖")
    write_json_atomic(stage / "stage_state.json", {
        "conversation_id": cid, "target_key": target_key, "allow_overwrite": allow_overwrite,
        "workspace_scope": scope,
        "staged_at": dt.datetime.now(dt.timezone.utc).isoformat(), "staged_target_snapshot": snap,
    })
    try:
        if stage_only:
            raise Busy("仅暂存，未修改正式数据")
        result = apply(root, stage, cid)
    except (Busy, TargetChanged) as exc:
        result = {"committed": False, "staged_only": True, "stage_reason": str(exc), "backup_dir": ""}
    result["doc_count"] = docs
    result["workspace_docs_copied"] = docs if result["committed"] else 0
    destination = workspace if result["committed"] else stage / "workspace_docs"
    result["docs_dir"] = str(destination) if docs else ""
    return result


def main():
    root = Path(os.environ.get("AGY_ROOT_OVERRIDE") or "~/.gemini/antigravity").expanduser().resolve()
    stage = Path(__file__).resolve().parent
    if sys.argv[1:2] == ["--request"]:
        req = json.load(sys.stdin)
        root = Path(req["root"]).resolve()
        if "rollback" in req:
            res = recover(root, Path(req["rollback"]).resolve())
        else:
            res = stage_import(root, Path(req["stage"]).resolve(), req["cid"], req["overwrite"],
                               req["targetKey"], req["stageOnly"], local_pull=True)
        print(json.dumps(res))
    elif sys.argv[1:2] == ["--rollback"] and len(sys.argv) == 3:
        recover(root, Path(sys.argv[2]).resolve())
        print("回滚成功")
    else:
        cid = read_json(stage / "native_manifest.json")["conversation_id"].lower()
        if not UUID_RE.fullmatch(cid):
            raise RuntimeError("非法会话 ID")
        apply(root, stage, cid, "--confirm-target-changed" in sys.argv)
        print("应用完成")


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        print(str(error), file=sys.stderr)
        sys.exit(3 if isinstance(error, TargetChanged) else 2 if isinstance(error, Busy) else 1)
