#!/usr/bin/env python3
"""backup_shutong.py 护栏测试：改过 backup_shutong.py 就跑一遍——/usr/bin/python3 scripts/backup_shutong_test.py

仅使用临时目录中的合成数据，恢复目标检查只判断路径。"""
import hashlib
import importlib.util
import io
import json
import lzma
import os
import shutil
import sqlite3
import sys
import tarfile
import tempfile
import time

REPO = os.path.join(os.path.dirname(os.path.abspath(__file__)), "backup_shutong.py")   # 被测脚本与本文件同目录
spec = importlib.util.spec_from_file_location("backup_shutong", REPO)
b = importlib.util.module_from_spec(spec)
spec.loader.exec_module(b)

T = tempfile.mkdtemp(prefix="shutong-guard-test-")
fails = []


def expect(name, cond, detail=""):
    print(("  ✓ " if cond else "  ✗ ") + name + ("——" + str(detail) if detail and not cond else ""))
    if not cond:
        fails.append(name)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def make_db(path, rows):
    for s in ("", "-wal", "-shm"):
        if os.path.exists(path + s):
            os.remove(path + s)
    c = sqlite3.connect(path)
    c.execute("PRAGMA journal_mode=WAL")
    c.execute("CREATE TABLE t(x)")
    c.executemany("INSERT INTO t VALUES (?)", [("第%d行的一些内容用来占位" % i,) for i in range(rows)])
    c.commit()
    c.close()
    for s in ("-wal", "-shm"):
        if os.path.exists(path + s):
            os.remove(path + s)


def make_archive(path, members, manifest):
    with lzma.open(path, "wb", preset=1) as z, tarfile.open(fileobj=z, mode="w|") as tf:
        for name, data in members:
            info = tarfile.TarInfo(name)
            info.size, info.mtime, info.mode = len(data), 0, 0o600
            tf.addfile(info, io.BytesIO(data))
        if manifest is not None:
            data = json.dumps(manifest).encode()
            info = tarfile.TarInfo("manifest.json")
            info.size, info.mtime = len(data), 0
            tf.addfile(info, io.BytesIO(data))
        data = b"restore"
        info = tarfile.TarInfo("restore.txt")
        info.size, info.mtime = len(data), 0
        tf.addfile(info, io.BytesIO(data))


def entry(name, data):
    return {name: {"bytes": len(data), "sha256": sha(data), "source": "~/.shutong/" + name}}


def caught(fn):
    try:
        fn()
        return None
    except (Exception, SystemExit) as e:
        return "%s: %s" % (type(e).__name__, e)


print("① 坏归档必须被 verify 拒绝")
good = os.path.join(T, "good.db")
make_db(good, 3000)
good_raw = open(good, "rb").read()
bad_db = os.path.join(T, "bad.db")
shutil.copy(good, bad_db)
raw = bytearray(good_raw)
raw[4096:4160] = bytes(64)          # 把第 2 页的页头抹掉
open(bad_db, "wb").write(raw)
bad_raw = bytes(raw)

A = os.path.join(T, "a.tar.xz")
make_archive(A, [("memory.db", good_raw)], {"kind": "daily", "files": dict(entry("memory.db", good_raw), **{"memory.db": {"bytes": len(good_raw), "sha256": "0" * 64, "source": "x"}})})
expect("清单哈希不对 → 拒", "清单不符" in str(caught(lambda: b.verify(A))), caught(lambda: b.verify(A)))

A = os.path.join(T, "b.tar.xz")
make_archive(A, [("memory.db", good_raw), ("corpus/x.md", b"extra")], {"kind": "daily", "files": entry("memory.db", good_raw)})
expect("归档里多出清单没有的文件 → 拒", "多出" in str(caught(lambda: b.verify(A))), caught(lambda: b.verify(A)))

A = os.path.join(T, "c.tar.xz")
make_archive(A, [("../evil", b"x")], {"kind": "daily", "files": entry("../evil", b"x")})
expect("越界路径 ../ → 拒", "越界路径" in str(caught(lambda: b.verify(A))), caught(lambda: b.verify(A)))

A = os.path.join(T, "d.tar.xz")
make_archive(A, [("/abs", b"x")], {"kind": "daily", "files": entry("/abs", b"x")})
expect("绝对路径 → 拒", "越界路径" in str(caught(lambda: b.verify(A))), caught(lambda: b.verify(A)))

A = os.path.join(T, "e.tar.xz")
make_archive(A, [("memory.db", good_raw)], None)
expect("没有清单 → 拒", "没有 manifest.json" in str(caught(lambda: b.verify(A))), caught(lambda: b.verify(A)))

A = os.path.join(T, "f.tar.xz")
make_archive(A, [("memory.db", bad_raw)], {"kind": "daily", "files": entry("memory.db", bad_raw)})
expect("哈希对得上但库本身坏了 → 拒（integrity_check）", "完整性检查未通过" in str(caught(lambda: b.verify(A))), caught(lambda: b.verify(A)))

A = os.path.join(T, "g.tar.xz")
make_archive(A, [("memory.db", good_raw)], {"kind": "daily", "files": entry("memory.db", good_raw)})
expect("完好的归档 → 通过", caught(lambda: b.verify(A)) is None and b.verify(A)["ok"] and b.verify(A)["files"] == 1, caught(lambda: b.verify(A)))

# 用刚刚通过校验的合成归档覆盖两个损坏场景。
with open(A, "rb") as archive:
    raw = archive.read()
A = os.path.join(T, "trunc.tar.xz")
open(A, "wb").write(raw[: int(len(raw) * 0.6)])
expect("合成归档截掉四成 → 拒", caught(lambda: b.verify(A)) is not None, "竟然通过了")
A = os.path.join(T, "flip.tar.xz")
r = bytearray(raw)
r[len(r) // 2] ^= 0x01
open(A, "wb").write(r)
expect("合成归档中间翻一个比特 → 拒", caught(lambda: b.verify(A)) is not None, "竟然通过了")

print("② 恢复目标护栏（用真实生产路径判断，只做判断不写入）")
for target in ("~/Backups/shutong/daily", "~/.shutong", "~/.shutong/corpus", "~/corpus", "~", "~/Backups/shutong", "~/.shutong/../.shutong/memory.db/.."):
    e = caught(lambda: b.guard_restore_target(os.path.expanduser(target)))
    expect("拒绝恢复到 %s" % target, isinstance(e, str) and e.startswith("SystemExit"), "没有被拒：" + str(e))
empty = os.path.join(T, "empty-restore-target")
expect("空的新目录 → 放行且权限 0700", b.guard_restore_target(empty) == empty and oct(os.stat(empty).st_mode & 0o777) == "0o700")

print("③ 取数护栏")
missing = os.path.join(T, "nowhere", "memory.db")
e = caught(lambda: b.db_snapshot(missing, os.path.join(T, "x.db")))
expect("生产库不在 → 报错", "拒绝继续" in str(e), e)
expect("报错且没有新建任何文件", not os.path.exists(missing) and not os.path.exists(os.path.join(T, "x.db")))
d = os.path.join(T, "snap.db")
size = b.db_snapshot(good, d)
expect("正常库 → 出快照并返回大小（%d 字节）" % size, size == len(good_raw) and os.path.getsize(d) == len(good_raw))
e = caught(lambda: b.db_snapshot(good, os.path.join(T, "snap2.db"), size * 10))
expect("快照不到给定下限 → 报错（骤缩护栏）", "不到上一份归档的一半" in str(e), e)

print("④ 整个 run 流程在临时「生产目录」上走一遍")
home = os.path.join(T, "home")
os.makedirs(os.path.join(home, "wiki"), exist_ok=True)
os.makedirs(os.path.join(home, "eval"), exist_ok=True)
os.makedirs(os.path.join(T, "corpus", "inbox"), exist_ok=True)
make_db(os.path.join(home, "memory.db"), 3000)
open(os.path.join(home, "config.json"), "w").write("{}")
open(os.path.join(home, "llm.json"), "w").write('{"api_key": "绝不入档"}')
open(os.path.join(home, "wiki", "A.md"), "w").write("百科页")
open(os.path.join(home, "eval", "set.json"), "w").write("[]")
open(os.path.join(home, "briefing-2026-01-01.md"), "w").write("简报")
open(os.path.join(home, "model_slots.json"), "w").write('{"llm_cloud": {"options": {"x": {"api_key": "绝不入档"}}}}')
for i in range(5):
    open(os.path.join(T, "corpus", "inbox", "语料%d.md" % i), "w").write("内容%d" % i)
b.SRC_HOME, b.SRC_CORPUS, b.LOCAL = home, os.path.join(T, "corpus"), os.path.join(T, "backups")
b.STATE, b.LOG = os.path.join(b.LOCAL, "state.json"), os.path.join(b.LOCAL, "backup.log")


def run(*args):
    sys.argv = ["backup_shutong.py"] + list(args)
    try:
        return b.main()
    except SystemExit as e:
        return e.code


tmp_before = len([n for n in os.listdir(tempfile.gettempdir()) if n.startswith("shutong-backup-")])
rc = run("run")
st = b.load_state()
print("     state.json：", st)
expect("kernel.db 不存在 → 整次 run 返回 1", rc == 1)
expect("daily 照常做成", len(b.stamps("daily")) == 1 and st.get("last_daily", "").startswith("daily-"))
expect("kernel 没有产出", b.stamps("kernel") == [])
expect("没有留下 .part", not any(n.endswith(".part") for k in ("daily", "kernel") for n in os.listdir(os.path.join(b.LOCAL, k)) if os.path.isdir(os.path.join(b.LOCAL, k))))
expect("没有留下临时工作目录", len([n for n in os.listdir(tempfile.gettempdir()) if n.startswith("shutong-backup-")]) == tmp_before)
expect("state 记了上次结果 failed", st.get("last_result") == "failed")

arc = os.path.join(b.LOCAL, "daily", b.stamps("daily")[0])
names = tarfile.open(arc, "r:xz").getnames()
print("     daily 归档成员：", [n for n in names if "/" not in n or n.count("/") == 1][:12])
expect("设置类文件入档", all(n in names for n in ("config.json", "wiki/A.md", "eval/set.json")))
expect("凭据文件 llm.json 没入档", "llm.json" not in names)
expect("带 API key 的 model_slots.json 没入档", "model_slots.json" not in names)
expect("每日简报历史入档", "briefing-2026-01-01.md" in names)
expect("语料入档", sum(1 for n in names if n.startswith("corpus/")) == 5)
expect("12 小时内再跑 daily → 跳过", run("run", "--only", "daily") == 0 and len(b.stamps("daily")) == 1)
expect("不带 --only 再跑：daily 跳过、缺的 kernel 仍重试并返回 1", run("run") == 1 and len(b.stamps("daily")) == 1 and "不需要做" not in open(b.LOG).read().split("run 开始")[-1])

make_db(os.path.join(home, "memory.db"), 1)
time.sleep(1.1)        # 避开首份归档的那一秒，确保这次是被骤缩护栏拦下，而不是同名拒绝
rc = run("run", "--force", "--only", "daily")
expect("库骤缩 → run 返回 1 且不产出", rc == 1 and len(b.stamps("daily")) == 1, (rc, b.stamps("daily")))
expect("库骤缩 → 日志写明原因", "不到上一份归档的一半" in open(b.LOG).read())
expect("库骤缩 → 不是被同名拒绝拦的", "同名归档已存在" not in open(b.LOG).read())
expect("库骤缩 → 旧归档原样还在", os.path.isfile(arc))
old_arc_sha = sha(open(arc, "rb").read())
real_now, b.now_str = b.now_str, (lambda: b.stamps("daily")[0][len("daily-"):-len(".tar.xz")])   # 把时间钉在已有归档那一秒
rc = run("run", "--force", "--only", "daily", "--accept-shrink")
expect("时间戳撞上已有归档 → 同名拒绝覆盖，旧归档一个比特没变", rc == 1 and len(b.stamps("daily")) == 1
       and sha(open(arc, "rb").read()) == old_arc_sha and "同名归档已存在" in open(b.LOG).read(), b.stamps("daily"))
b.now_str = real_now
time.sleep(1.1)
rc = run("run", "--force", "--only", "daily", "--accept-shrink")
expect("--accept-shrink → 照做", rc == 0 and len(b.stamps("daily")) == 2, (rc, b.stamps("daily")))
expect("--accept-shrink → 新基线落 state", b.load_state()["daily_db_bytes"] == os.path.getsize(os.path.join(home, "memory.db")))

shutil.rmtree(os.path.join(T, "corpus"))
time.sleep(1.1)
rc = run("run", "--force", "--only", "daily")
expect("语料目录不在 → run 返回 1 且不产出", rc == 1 and len(b.stamps("daily")) == 2, (rc, b.stamps("daily")))
expect("语料目录不在 → 日志写明原因", "语料目录不在" in open(b.LOG).read())

for k in list(b.SETS):
    for f in b.stamps(k):
        os.remove(os.path.join(b.LOCAL, k, f))
for i in range(35):
    os.makedirs(os.path.join(b.LOCAL, "daily"), exist_ok=True)
    open(os.path.join(b.LOCAL, "daily", "daily-202501%02d-040000.tar.xz" % (i + 1)), "w").write("x")
expect("清理只保留最新 30 份", len(b.prune("daily")) == 5 and len(b.stamps("daily")) == 30)

# .upgrade.lock silence check (active skips cleanly; stale allows backup)
lock_dir = os.path.join(home, "backups", "upgrades")
os.makedirs(lock_dir, exist_ok=True)
lock_file = os.path.join(lock_dir, ".upgrade.lock")
with open(lock_file, "w", encoding="utf-8") as f:
    json.dump(
        {
            "pid": os.getpid(),
            "owner": "test",
            "operation": "apply",
            "restore_point_id": "rp-test",
            "started_at": int(time.time()),
            "expires_at": int(time.time()) + 300,
        },
        f,
    )
expect("active .upgrade.lock detected", b.upgrade_lock_active(home) is True)
kernel_before = list(b.stamps("kernel"))
rc_locked_sched = run("run", "--only", "kernel")
expect("active .upgrade.lock skips scheduled backup cleanly (rc 0)", rc_locked_sched == 0 and b.stamps("kernel") == kernel_before)
rc_locked_force = run("run", "--force", "--only", "kernel")
expect("active .upgrade.lock reports skipped on forced backup (rc 75)", rc_locked_force == 75 and b.stamps("kernel") == kernel_before)
with open(lock_file, "w", encoding="utf-8") as f:
    f.write("[]")
expect("non-dict .upgrade.lock JSON ignored safely", b.upgrade_lock_active(home) is False)
with open(lock_file, "w", encoding="utf-8") as f:
    json.dump(
        {
            "pid": 999999,
            "owner": "old",
            "operation": "apply",
            "restore_point_id": "rp-old",
            "started_at": 1,
            "expires_at": 2,
        },
        f,
    )
expect("stale .upgrade.lock ignored", b.upgrade_lock_active(home) is False)
os.remove(lock_file)

print()
print("测试结果：%d 项失败 ｜ 临时目录 %s" % (len(fails), T))
if "--keep" not in sys.argv:
    shutil.rmtree(T, ignore_errors=True)
sys.exit(1 if fails else 0)
