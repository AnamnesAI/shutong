#!/usr/bin/env python3
"""书童生产数据备份：tar.xz 归档 → ~/Backups/shutong/（同盘，和生产目录互不相干）。

书童的生产数据横跨两个目录：~/.shutong（生产家目录）与 ~/corpus（语料原件——代码按
「ST_HOME 的兄弟目录 corpus/inbox」解析，所以它在 ~/.shutong 外面）。两个都要备份。

归档分两个，都是普通的 .tar.xz（系统自带的 tar 就能解开），目录权限仅本人可读：
  daily   memory.db（SQLite 在线备份）+ ~/corpus 整目录 + ~/.shutong 下的少量不可再生的文件
          （config.json、ontology.json、eval/、wiki/、briefing-*.md 每日简报历史）。约 9M，保留 30 份。
  kernel  kernel.db（SQLite 在线备份）。约 500M，保留 4 份。
          它不是可重建的派生物：图谱真相源、入库/导入账本、用量日志都在里面。
不进归档的：凭据（auth.json、llm.json、model_slots.json、remote_access.json、各 token、密钥、
root-password）、可重新下载的（models/、updater/）、可从库里重建的索引、日志、backups/。
凭据在恢复之后要重新配置。

三道护栏：
  · 每个归档写完立即回读：清单逐文件比对 sha256 + 解压后的库跑 integrity_check；不过就删掉。
  · 生产库或语料目录不在了，就报错停下——绝不在生产位置新建空库，也不动旧归档。
  · 库比上一份归档小了一半以上，同样停下（多半是生产目录被删后重建出了空库）；
    确认数据确实清理过，用 run --accept-shrink 继续。

这只是同盘备份：防的是清理工具或误命令删生产目录，防不了磁盘故障——机器之外的副本靠 Time Machine。
失败不会主动通知任何人：看 status 或 backup.log。

用法：
  backup_shutong.py run [--force] [--only daily|kernel] [--accept-shrink]   做归档（12 小时内做过的默认跳过）
  backup_shutong.py verify <归档.tar.xz>... [--restore-to 空目录]            回读校验 / 实际恢复
  backup_shutong.py install | uninstall | status                            launchd 用户代理：每天 04:10，12:10 补跑

只依赖 macOS 自带组件；兼容系统自带的 python 3.9。
"""
import argparse
import datetime
import fcntl
import glob
import hashlib
import io
import json
import lzma
import os
import plistlib
import shutil
import sqlite3
import subprocess
import sys
import tarfile
import tempfile
import time

HOME = os.path.expanduser("~")
_ST_HOME_ENV = os.environ.get("ST_HOME", "").strip()
SRC_HOME = os.path.abspath(_ST_HOME_ENV) if _ST_HOME_ENV else os.path.join(HOME, ".shutong")
SRC_CORPUS = (
    os.path.join(os.path.dirname(SRC_HOME), "corpus")
    if _ST_HOME_ENV
    else os.path.join(HOME, "corpus")
)
_BACKUPS_ENV = os.environ.get("ST_BACKUPS_DIR", "").strip()
LOCAL = os.path.abspath(_BACKUPS_ENV) if _BACKUPS_ENV else os.path.join(HOME, "Backups", "shutong")
BACKUP_SKIPPED_LOCK_EXIT_CODE = 75
SETS = {"daily": ["memory.db"], "kernel": ["kernel.db"]}
EXTRAS = ["config.json", "ontology.json", "eval", "wiki", "briefing-*.md"]   # daily 顺带的设置类文件与简报历史；凭据一律不在此列
RETENTION = {"daily": 30, "kernel": 4}
FRESH_HOURS = 12            # 12 小时内已有归档则不重做（手动重跑、12:10 补跑都不堆垃圾）
SHRINK = 0.5                # 库快照不足上一份归档的一半 → 视为异常
XZ_PRESET = 6
LAUNCH_LABEL = "shutong.backup"
PLIST = os.path.join(HOME, "Library", "LaunchAgents", LAUNCH_LABEL + ".plist")
LOG = os.path.join(LOCAL, "backup.log")
STATE = os.path.join(LOCAL, "state.json")
EXT = ".tar.xz"

RESTORE_TXT = """书童备份归档 · {kind} · 制作于 {made_at}

内容
  manifest.json    清单：每个文件的 sha256、字节数、来源路径
  restore.txt      本文件
{body}
恢复
  1. 先停书童内核：launchctl bootout gui/$(id -u)/shutong.kernel
  2. 建议先恢复到临时目录核对，再放回原位：
       tar -xJf {name} -C /tmp/shutong-restore
       或：backup_shutong.py verify {name} --restore-to /tmp/shutong-restore
  3. 顶层文件与 wiki/、eval/ 放回 ~/.shutong/（memory.db、kernel.db 等）；corpus/ 放回 ~/corpus/。
  4. 凭据不在这个归档里（auth.json、llm.json、model_slots.json、remote_access.json、各 token、密钥），
     恢复后重新配置。
  5. 重新拉起内核：launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/shutong.kernel.plist
"""

BODY = {
    "daily": """  memory.db        书童主库（记忆、规则、路由、标记、审计）
  config.json      设置项
  ontology.json    本体词表
  eval/            评测集
  wiki/            实体百科页
  briefing-*.md    每日简报历史
  corpus/…         语料原件整目录（来源 ~/corpus）""",
    "kernel": """  kernel.db        内核库（图谱真相源、入库与导入账本、检索块、用量与作业记录）""",
}


def tilde(p):
    return p.replace(HOME, "~")


def now_str():
    return datetime.datetime.now().strftime("%Y%m%d-%H%M%S")


def log(msg):
    line = "%s  %s" % (datetime.datetime.now().strftime("%Y-%m-%d %H:%M:%S"), msg)
    print(line)
    try:
        os.makedirs(LOCAL, mode=0o700, exist_ok=True)
        with open(LOG, "a", encoding="utf-8") as f:
            f.write(line + "\n")
    except OSError:
        pass


def load_state():
    try:
        with open(STATE, encoding="utf-8") as f:
            return json.load(f)
    except (OSError, ValueError):
        return {}


def save_state(**kw):
    st = load_state()
    st.update(kw)
    with open(STATE, "w", encoding="utf-8") as f:
        json.dump(st, f, ensure_ascii=False, indent=1)


# 取数 ----------

def db_snapshot(src, dst, floor=None):
    """SQLite 在线备份，保证对运行中的库一致。
    生产库不在就报错：sqlite3.connect 会新建文件，绝不能让它落在生产位置。
    floor 给了的话，快照小于它视为异常（见 SHRINK）。
    系统 python 链接的苹果 SQLite 关闭后会在生产库旁留下 0 字节的 -wal 和 -shm（该库默认如此），
    无害：书童自己的程序下次连这个库时顺手收走，这里不去动它。"""
    if not os.path.isfile(src):
        raise RuntimeError("生产库不在，拒绝继续（更不会新建）：%s" % tilde(src))
    s = sqlite3.connect(src, timeout=60)
    d = sqlite3.connect(dst)
    try:
        s.backup(d)
    finally:
        d.close()
        s.close()
    size = os.path.getsize(dst)
    if floor and size < floor:
        raise RuntimeError("库快照只有 %.1fM，不到上一份归档的一半——多半是生产目录被删后重建出了空库。"
                           "这次不归档，旧归档也不动；确认数据确实清理过就用 run --accept-shrink 继续" % (size / 1048576))
    return size


def integrity(db):
    """返回 integrity_check 的结论。immutable=1：只读核查不产生 -wal/-shm。
    坏库有时不返回结论而是直接抛错，这里也收成一句话，由调用方按「不是 ok」处理。"""
    try:
        c = sqlite3.connect("file:%s?mode=ro&immutable=1" % db, uri=True, timeout=60)
        try:
            return c.execute("PRAGMA integrity_check").fetchone()[0]
        finally:
            c.close()
    except sqlite3.Error as e:
        return "%s: %s" % (type(e).__name__, e)


class Hashing:
    """包在文件对象外：tarfile 读多少就哈希多少，清单与归档内容出自同一次读取。"""

    def __init__(self, f):
        self.f, self.h = f, hashlib.sha256()

    def read(self, n=-1):
        b = self.f.read(n)
        self.h.update(b)
        return b


# 归档 ----------

def add_file(tf, path, arc, files, source_prefix):
    """把一个文件写进归档，并在清单里记下它的字节数与 sha256。"""
    st = os.stat(path)
    info = tarfile.TarInfo(arc)
    info.size, info.mtime, info.mode = st.st_size, int(st.st_mtime), 0o600
    with open(path, "rb") as f:
        w = Hashing(f)
        tf.addfile(info, w)
    files[arc] = {"bytes": info.size, "sha256": w.h.hexdigest(), "source": source_prefix + arc}


def add_tree(tf, root0, arc_prefix, files, source_prefix, skipped):
    """把一个目录树里的普通文件逐个写进归档，返回个数。
    目录随时会被别的任务写入：打包期间读不到的条目跳过并记下，不让整次备份失败。"""
    def note(e):
        skipped.append("%s（%s）" % (tilde(e.filename), type(e).__name__))

    n = 0
    for root, dirs, names in os.walk(root0, onerror=note):
        dirs.sort()
        for name in sorted(names):
            p = os.path.join(root, name)
            arc = arc_prefix + os.path.relpath(p, root0)
            try:
                if os.path.isfile(p):
                    add_file(tf, p, arc, files, source_prefix)
                    n += 1
            except (FileNotFoundError, PermissionError) as e:
                skipped.append("%s（%s）" % (arc, type(e).__name__))
    return n


def build(kind, out, accept_shrink=False):
    """把一类数据流式写成 tar.xz（先落 .part，回读校验通过后再改名）。"""
    part = out + ".part"
    work = tempfile.mkdtemp(prefix="shutong-backup-")
    man = {"kind": kind, "made_at": datetime.datetime.now().isoformat(timespec="seconds"), "files": {}}
    prev = load_state().get(kind + "_db_bytes")
    floor = None if accept_shrink or not prev else prev * SHRINK
    try:
        with lzma.open(part, "wb", preset=XZ_PRESET) as z, tarfile.open(fileobj=z, mode="w|") as tf:
            for db in SETS[kind]:
                raw = os.path.join(work, db)
                db_snapshot(os.path.join(SRC_HOME, db), raw, floor)
                add_file(tf, raw, db, man["files"], "~/.shutong/")
                os.remove(raw)
            skipped = []
            if kind == "daily":
                if not os.path.isdir(SRC_CORPUS):
                    raise RuntimeError("语料目录不在，拒绝继续：%s" % tilde(SRC_CORPUS))
                man["corpus_files"] = add_tree(tf, SRC_CORPUS, "corpus/", man["files"], "~/", skipped)
                log("  语料 %d 个文件入档" % man["corpus_files"])
                for name in EXTRAS:
                    for p in sorted(glob.glob(os.path.join(SRC_HOME, name))):
                        arc = os.path.relpath(p, SRC_HOME)
                        if os.path.isfile(p):
                            add_file(tf, p, arc, man["files"], "~/.shutong/")
                        elif os.path.isdir(p):
                            add_tree(tf, p, arc + "/", man["files"], "~/.shutong/", skipped)
            if skipped:
                log("  ⚠ 有 %d 个条目没读到，已跳过：%s" % (len(skipped), skipped[:5]))
            man["skipped"] = skipped
            for name, text in (("manifest.json", json.dumps(man, ensure_ascii=False, indent=1)),
                               ("restore.txt", RESTORE_TXT.format(kind=kind, made_at=man["made_at"],
                                                                  name=os.path.basename(out), body=BODY[kind]))):
                blob = text.encode("utf-8")
                info = tarfile.TarInfo(name)
                info.size, info.mtime, info.mode = len(blob), int(time.time()), 0o600
                tf.addfile(info, io.BytesIO(blob))
    except BaseException:
        if os.path.exists(part):
            os.remove(part)
        raise
    finally:
        shutil.rmtree(work, ignore_errors=True)
    return man


def copy_out(f, dst):
    """把归档里的一个成员写到 dst。"""
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    with open(dst, "wb") as o:
        shutil.copyfileobj(f, o)


def verify(path, restore_to=None):
    """回读归档：清单逐文件比对 sha256（多一个少一个都算不符）；数据库解压到临时文件跑 integrity_check。
    给了 restore_to 就把内容写出。"""
    res = {"ok": False}
    tmp = tempfile.mkdtemp(prefix="shutong-verify-")
    try:
        with tarfile.open(path, "r:xz") as tf:
            man, hashes, n = None, {}, 0
            for m in tf:
                if m.name.startswith("/") or ".." in m.name.split("/"):
                    raise RuntimeError("归档里有越界路径：%s" % m.name)
                if not m.isfile():
                    continue
                f = tf.extractfile(m)
                if m.name == "manifest.json":
                    man = json.loads(f.read().decode("utf-8"))
                    if restore_to:
                        copy_out(io.BytesIO(json.dumps(man, ensure_ascii=False, indent=1).encode("utf-8")),
                                 os.path.join(restore_to, "manifest.json"))
                    continue
                if m.name == "restore.txt":
                    if restore_to:
                        copy_out(f, os.path.join(restore_to, "restore.txt"))
                    continue
                n += 1
                db = m.name in ("memory.db", "kernel.db")
                dst = os.path.join(tmp, m.name) if db else (os.path.join(restore_to, m.name) if restore_to else os.devnull)
                if restore_to and not db:
                    os.makedirs(os.path.dirname(dst), exist_ok=True)
                h = hashlib.sha256()
                with open(dst, "wb") as o:
                    for b in iter(lambda: f.read(1 << 20), b""):
                        h.update(b)
                        o.write(b)
                hashes[m.name] = h.hexdigest()
                if db:
                    res.setdefault("integrity", {})[m.name] = integrity(dst)
                    if restore_to:
                        shutil.copy2(dst, os.path.join(restore_to, m.name))
                    os.remove(dst)
            if man is None:
                raise RuntimeError("归档里没有 manifest.json")
            bad = [k for k, v in man["files"].items() if hashes.get(k) != v["sha256"]]
            extra = [k for k in hashes if k not in man["files"]]
            if bad or extra:
                raise RuntimeError("归档内容与清单不符：不符 %s%s ｜ 多出 %s" % (
                    bad[:5], "…" if len(bad) > 5 else "", extra[:5]))
            res.update(ok=all(v == "ok" for v in res.get("integrity", {}).values()), files=n,
                       kind=man.get("kind"), made_at=man.get("made_at"))
            if not res["ok"]:
                raise RuntimeError("解压后的数据库完整性检查未通过：%s" % res.get("integrity"))
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    return res


def guard_restore_target(d):
    d = os.path.abspath(d)
    if os.path.exists(d) and os.listdir(d):
        raise SystemExit("恢复目标目录非空，拒绝覆盖：%s（请给一个空目录）" % d)
    for live in (SRC_HOME, SRC_CORPUS, LOCAL):
        lr, dr = os.path.realpath(live), os.path.realpath(d)
        if dr == lr or dr.startswith(lr + os.sep) or lr.startswith(dr + os.sep):
            raise SystemExit("恢复目标不能与数据目录或备份目录重叠：%s" % d)
    os.makedirs(d, mode=0o700, exist_ok=True)
    return d


def stamps(kind):
    d = os.path.join(LOCAL, kind)
    if not os.path.isdir(d):
        return []
    return sorted(f for f in os.listdir(d) if f.startswith(kind + "-") and f.endswith(EXT))


def stamp_time(name):
    return datetime.datetime.strptime(name.split("-", 1)[1][:-len(EXT)], "%Y%m%d-%H%M%S")


def prune(kind):
    gone = []
    for f in stamps(kind)[::-1][RETENTION[kind]:]:
        try:
            os.remove(os.path.join(LOCAL, kind, f))
            gone.append(f)
        except OSError as e:
            log("  清理旧归档失败 %s/%s：%s" % (kind, f, e))
    return gone


# 子命令 ----------

def upgrade_lock_active(src_home=None):
    """Return True if an active, unexpired `.upgrade.lock` exists for a live PID."""
    base = src_home or SRC_HOME
    lock_path = os.path.join(base, "backups", "upgrades", ".upgrade.lock")
    if not os.path.isfile(lock_path):
        return False
    try:
        with open(lock_path, encoding="utf-8") as f:
            info = json.load(f)
        if not isinstance(info, dict):
            return False
        pid = int(info.get("pid", 0))
        expires_at = float(info.get("expires_at", 0))
        if pid <= 0 or expires_at <= time.time():
            return False
        os.kill(pid, 0)
        return True
    except PermissionError:
        return True
    except (OSError, ValueError, TypeError):
        return False


def cmd_run(a):
    if upgrade_lock_active(SRC_HOME):
        log("run：skipped_upgrade_lock（检测到有效 .upgrade.lock，升级进行中，跳过本轮备份）")
        return BACKUP_SKIPPED_LOCK_EXIT_CODE if a.force else 0
    os.makedirs(LOCAL, mode=0o700, exist_ok=True)
    lock = open(os.path.join(LOCAL, ".lock"), "a")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        raise SystemExit("已有一次备份在跑，退出")
    # 上次中途失败留下的 .part 一律清掉（能走到这里说明没有别的备份在跑）
    for kind in SETS:
        d = os.path.join(LOCAL, kind)
        if os.path.isdir(d):
            for f in os.listdir(d):
                if f.endswith(".part"):
                    os.remove(os.path.join(d, f))
    kinds = [a.only] if a.only else list(SETS)
    plan = []
    for kind in kinds:
        fs = stamps(kind)
        if a.force or not fs or datetime.datetime.now() - stamp_time(fs[-1]) > datetime.timedelta(hours=FRESH_HOURS):
            plan.append(kind)
    if not plan:
        log("run：不需要做（%d 小时内都已有归档）" % FRESH_HOURS)
        return 0
    log("run 开始 ｜ 计划 %s" % " + ".join(plan))
    failed, now = False, now_str()
    for kind in plan:
        t0 = time.time()
        os.makedirs(os.path.join(LOCAL, kind), mode=0o700, exist_ok=True)
        out = os.path.join(LOCAL, kind, "%s-%s%s" % (kind, now, EXT))
        try:
            if os.path.exists(out):
                raise RuntimeError("同名归档已存在，拒绝覆盖：%s" % os.path.basename(out))
            man = build(kind, out, a.accept_shrink)
            res = verify(out + ".part")
            os.rename(out + ".part", out)
            os.chmod(out, 0o600)
            log("  %s 归档做好并回读校验通过：%s ｜ 文件 %d 个 ｜ 归档 %.1fM ｜ 完整性 %s ｜ 用时 %.0fs" % (
                kind, os.path.basename(out), res["files"], os.path.getsize(out) / 1048576, res["integrity"], time.time() - t0))
            st = {"last_" + kind: os.path.basename(out),
                  kind + "_db_bytes": sum(v["bytes"] for k, v in man["files"].items() if k in SETS[kind])}
            if kind == "daily":
                prev_n = load_state().get("corpus_files")
                if prev_n and man["corpus_files"] < prev_n * 0.9:
                    log("  ⚠ 语料文件数比上一份归档少了一成以上：%d → %d，确认一下是不是被删了" % (prev_n, man["corpus_files"]))
                st["corpus_files"] = man["corpus_files"]
            save_state(**st)
            gone = prune(kind)
            if gone:
                log("  %s 保留 %d 份，清理 %d 份旧的" % (kind, RETENTION[kind], len(gone)))
        except Exception as e:
            failed = True
            log("⛔ %s 备份失败：%s ｜ %s" % (kind, type(e).__name__, e))
            if os.path.exists(out + ".part"):
                os.remove(out + ".part")
    save_state(last_run=datetime.datetime.now().isoformat(timespec="seconds"), last_result="failed" if failed else "ok")
    log("run 结束 ｜ %s" % ("有失败项，见上" if failed else "全部成功"))
    return 1 if failed else 0


def cmd_verify(a):
    if a.restore_to and len(a.archives) != 1:
        raise SystemExit("--restore-to 一次只恢复一个归档")
    target = guard_restore_target(a.restore_to) if a.restore_to else None
    rc = 0
    for p in a.archives:
        t0 = time.time()
        try:
            res = verify(p, target)
            log("verify 通过 ｜ %s ｜ 制作于 %s ｜ 文件 %d 个全部与清单相符 ｜ 完整性 %s ｜ 用时 %.0fs%s" % (
                os.path.basename(p), res["made_at"], res["files"], res["integrity"], time.time() - t0,
                " ｜ 已恢复到 %s" % target if target else ""))
        except Exception as e:
            rc = 1
            log("verify 未通过 ｜ %s ｜ %s: %s" % (os.path.basename(p), type(e).__name__, e))
    return rc


def launch_python():
    # 系统 python 的真实路径在 Xcode / 命令行工具目录下，工具一升级就可能变；启动项里写稳定的系统入口
    exe = sys.executable
    return "/usr/bin/python3" if exe.startswith(("/Library/Developer/", "/Applications/Xcode")) else exe


def cmd_install(a):
    here = os.path.abspath(__file__)
    if here.startswith(tempfile.gettempdir()):
        raise SystemExit("脚本在临时目录里，迟早被清掉——先放到固定位置再装：%s" % tilde(here))
    os.makedirs(LOCAL, mode=0o700, exist_ok=True)
    os.makedirs(os.path.dirname(PLIST), exist_ok=True)
    py = launch_python()
    doc = {"Label": LAUNCH_LABEL,
           "ProgramArguments": [py, here, "run"],
           # 04:10 主时段；12:10 补跑——04:10 跑成过的话这里 12 小时内已有归档，会直接跳过
           "StartCalendarInterval": [{"Hour": 4, "Minute": 10}, {"Hour": 12, "Minute": 10}],
           "RunAtLoad": False, "ProcessType": "Background", "Nice": 10,
           "StandardOutPath": os.path.join(LOCAL, "launchd.out.log"),
           "StandardErrorPath": os.path.join(LOCAL, "launchd.err.log")}
    with open(PLIST, "wb") as f:
        plistlib.dump(doc, f)
    uid = str(os.getuid())
    subprocess.run(["/bin/launchctl", "bootout", "gui/%s/%s" % (uid, LAUNCH_LABEL)], capture_output=True)
    r = subprocess.run(["/bin/launchctl", "bootstrap", "gui/" + uid, PLIST], capture_output=True, text=True)
    if r.returncode != 0:
        raise SystemExit("launchctl bootstrap 失败：%s" % r.stderr.strip()[:300])
    log("已安装定时备份 %s：每天 04:10（12:10 补跑）｜ 解释器 %s ｜ 脚本 %s" % (tilde(PLIST), py, tilde(here)))
    return 0


def cmd_uninstall(a):
    subprocess.run(["/bin/launchctl", "bootout", "gui/%s/%s" % (os.getuid(), LAUNCH_LABEL)], capture_output=True)
    if os.path.exists(PLIST):
        os.remove(PLIST)
    log("已卸载定时备份（已有的归档保留）")
    return 0


def cmd_status(a):
    st = load_state()
    for kind in SETS:
        fs = stamps(kind)
        mb = sum(os.path.getsize(os.path.join(LOCAL, kind, f)) for f in fs) / 1048576
        print("  %-6s %2d 份（保留 %d）｜ 最新 %s ｜ 共 %.0fM" % (
            kind, len(fs), RETENTION[kind], fs[-1][len(kind) + 1:-len(EXT)] if fs else "无", mb))
    print("  上次运行：%s ｜ 结果：%s" % (st.get("last_run", "从未"), st.get("last_result", "—")))
    print("  定时任务：%s ｜ 日志：%s" % (tilde(PLIST) if os.path.exists(PLIST) else "未安装", tilde(LOG)))
    r = subprocess.run(["/bin/launchctl", "print", "gui/%s/%s" % (os.getuid(), LAUNCH_LABEL)], capture_output=True, text=True)
    for line in r.stdout.splitlines():
        if any(k in line for k in ("state =", "last exit code", "runs =", "program =")):
            print("  launchctl：" + line.strip())
    return 0


def main():
    if sys.version_info < (3, 6):
        raise SystemExit("需要 python 3.6 及以上")
    ap = argparse.ArgumentParser(description="书童生产数据备份（tar.xz 归档 → ~/Backups/shutong/）")
    sp = ap.add_subparsers(dest="cmd")
    p = sp.add_parser("run")
    p.add_argument("--force", action="store_true", help="无论多新都重做（发版前用）")
    p.add_argument("--only", choices=sorted(SETS), help="只做其中一个")
    p.add_argument("--accept-shrink", action="store_true", help="库比上一份归档小一半以上也照做（数据确实清理过时用）")
    p.set_defaults(fn=cmd_run)
    p = sp.add_parser("verify")
    p.add_argument("archives", nargs="+")
    p.add_argument("--restore-to", help="把内容解压到这个空目录（不能是生产目录）")
    p.set_defaults(fn=cmd_verify)
    sp.add_parser("install").set_defaults(fn=cmd_install)
    sp.add_parser("uninstall").set_defaults(fn=cmd_uninstall)
    sp.add_parser("status").set_defaults(fn=cmd_status)
    a = ap.parse_args()
    if not getattr(a, "fn", None):
        ap.print_help()
        return 2
    return a.fn(a)


if __name__ == "__main__":
    sys.exit(main())
