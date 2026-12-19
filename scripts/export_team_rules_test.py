#!/usr/bin/env python3
"""export_team_rules_test.py — export_team_rules.py 的离线单测（标准库 unittest）。

运行：python3 -I scripts/export_team_rules_test.py
不读真实令牌文件（~/.shutong）、不连任何内核：网络路径用假的 open_no_redirect 打桩；
重定向用例在本机 127.0.0.1 随机端口起两个临时 HTTP 服务，令牌用假的占位值。
"""
import contextlib
import io
import json
import os
import subprocess
import sys
import tempfile
import threading
import unittest
import urllib.request
import warnings
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import export_team_rules as etr  # noqa: E402

FAKE_TOKEN = "fake-token-for-test-DO-NOT-LEAK-0123456789"

# 形状对齐 apps/kernel/src/api_rules.rs:rules_api 的 rules 数组行
RULES_RESPONSE = {
    "rules": [
        {"id": "r3", "scope": "space", "space_id": "demo", "kind": "manual", "title": "空间规则-后",
         "content": "空间层内容B", "status": "active", "confidence": 0.9, "evidence": [],
         "updated_at": "2026-12-02T10:00:00", "outcomes": {}},
        {"id": "r1", "scope": "global", "space_id": "", "kind": "manual", "title": "全局规则",
         "content": "全局内容", "status": "active", "confidence": 1.0, "evidence": [],
         "updated_at": "2026-10-01T08:00:00", "outcomes": {}},
        {"id": "r4", "scope": "space", "space_id": "demo", "kind": "learned", "title": "空间规则-先",
         "content": "空间层内容A", "status": "active", "confidence": 0.5, "evidence": [],
         "updated_at": "2026-11-01T09:30:00", "outcomes": {}},
        {"id": "r2", "scope": "owner", "space_id": "", "kind": "manual", "title": "已撤销规则",
         "content": "不该出现", "status": "dismissed", "confidence": 1.0, "evidence": [],
         "updated_at": "2026-12-10T09:30:00", "outcomes": {}},
        {"id": "r5", "scope": "global", "space_id": "", "kind": "manual", "title": "待确认规则",
         "content": "也不该出现", "status": "pending", "confidence": 1.0, "evidence": [],
         "updated_at": "2026-12-11T09:30:00", "outcomes": {}},
        "id-不是字典的脏行",
        {"id": "r6", "scope": "global", "title": 123, "content": "字段类型不对", "status": "active",
         "updated_at": "2026-12-11T09:30:00"},
    ],
    "stack": [],
}


class _Server:
    """127.0.0.1 随机端口上的临时 HTTP 服务，记录收到的请求。"""

    def __init__(self, status=200, location=None):
        self.requests = []
        srv = self

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                srv.requests.append((self.path, self.headers.get("x-shutong-key")))
                self.send_response(status)
                if location:
                    self.send_header("Location", location)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b'{"rules": []}')

            def log_message(self, *args):
                pass

        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.httpd.server_address[1]
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()

    def url(self, path="/api/v2/rules"):
        return "http://127.0.0.1:%d%s" % (self.port, path)

    def close(self):
        self.httpd.shutdown()
        self.httpd.server_close()


def write_json(tmpdir, payload, name="rules.json"):
    p = os.path.join(tmpdir, name)
    with open(p, "w", encoding="utf-8") as f:
        json.dump(payload, f, ensure_ascii=False)
    return p


class ExportTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = self.tmp.name

    def tearDown(self):
        self.tmp.cleanup()

    def run_main(self, argv):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = etr.main(argv)
        return code, out.getvalue(), err.getvalue()

    def test_offline_content_and_order(self):
        code, out, err = self.run_main([
            "--from-json", write_json(self.dir, RULES_RESPONSE), "--space", "demo",
            "--include-global", "--out", os.path.join(self.dir, "team_rules.md")])
        self.assertEqual(code, 0, err)
        with open(os.path.join(self.dir, "team_rules.md"), encoding="utf-8") as f:
            text = f.read()
        lines = text.splitlines()
        self.assertTrue(lines[0].startswith("<!-- 书童规则栈快照 · 空间 demo · "))
        self.assertTrue(lines[0].endswith(" · 共 3 条 -->"))
        # scope 升序：global < owner(无 active) < space；同 scope 内 updated_at 升序
        self.assertEqual(lines[1], "- **全局规则**：全局内容（更新 2026-10-01）")
        self.assertEqual(lines[2], "- **空间规则-先**：空间层内容A（更新 2026-11-01）")
        self.assertEqual(lines[3], "- **空间规则-后**：空间层内容B（更新 2026-12-02）")
        self.assertEqual(len(lines), 4)
        self.assertTrue(text.endswith("\n"))
        self.assertIn("已导出团队规则快照", out)
        self.assertIn("共 3 条", out)
        self.assertEqual(etr.count_snapshot_rules(text), 3)

    def test_space_only_excludes_global_and_owner(self):
        """--space-only：只导该空间自己这一层，不带全局层（用于导出公开/团队空间快照）。"""
        rows = etr.active_rules(RULES_RESPONSE["rules"], space_only=True)
        self.assertEqual([r[2] for r in rows], ["空间规则-先", "空间规则-后"])
        path = os.path.join(self.dir, "team_rules.md")
        code, out, err = self.run_main([
            "--from-json", write_json(self.dir, RULES_RESPONSE), "--space", "demo",
            "--out", path, "--space-only"])
        self.assertEqual(code, 0, err)
        with open(path, encoding="utf-8") as f:
            lines = f.read().splitlines()
        self.assertTrue(lines[0].endswith(" · 仅空间层 · 共 2 条 -->"), lines[0])
        self.assertNotIn("全局规则", "\n".join(lines))
        self.assertIn("共 2 条", out)
        self.assertIn("仅空间层", out)
        # 缺省仅导出目标空间
        self.assertEqual(len(etr.active_rules(RULES_RESPONSE["rules"])), 2)
        code, out, err = self.run_main([
            "--from-json", write_json(self.dir, RULES_RESPONSE), "--space", "demo",
            "--out", path])
        self.assertEqual(code, 0, err)
        with open(path, encoding="utf-8") as f:
            self.assertIn("仅空间层", f.readline())
        self.assertEqual(os.stat(path).st_mode & 0o777, 0o600)

    def test_home_paths_are_portable(self):
        """规则正文里的本机家目录路径写成 ~：快照要拷到别的仓库，不带用户名与家目录。"""
        payload = {"rules": [
            {"id": "p1", "scope": "space", "space_id": "demo", "title": "设计文档位置",
             "content": "以 /Users/alice/IdeaProjects/proj/doc/v1.0.md 为准（多行\n第二行）",
             "status": "active", "updated_at": "2026-12-06T10:00:00"},
            {"id": "p2", "scope": "space", "space_id": "demo", "title": "不含路径",
             "content": "普通规则 /api/x/y 与 C:\\Users\\bob 以及 /home/alice/test", "status": "active",
             "updated_at": "2026-12-07T10:00:00"},
        ]}
        text = etr.export_offline(write_json(self.dir, payload), "demo")
        self.assertNotIn("/Users/", text)
        self.assertNotIn("alice", text)
        self.assertIn("~/IdeaProjects/proj/doc/v1.0.md", text)
        self.assertIn("/api/x/y", text)
        self.assertNotIn("bob", text)
        self.assertIn("~/test", text)

    def test_mixed_spaces(self):
        row = RULES_RESPONSE["rules"][0]
        rows = [row, dict(row, space_id="another"), dict(row, space_id=None)]
        for only in (True, False):
            self.assertEqual(len(etr.active_rules(rows, only, "demo")), 1)

    def test_only_active(self):
        rows = etr.active_rules(RULES_RESPONSE["rules"], space_only=False)
        self.assertEqual([r[2] for r in rows], ["全局规则", "空间规则-先", "空间规则-后"])
        text = etr.export_offline(write_json(self.dir, RULES_RESPONSE), "demo")
        for banned in ("已撤销规则", "不该出现", "待确认规则", "也不该出现", "字段类型不对"):
            self.assertNotIn(banned, text)

    def test_empty_result_writes_zero(self):
        out_path = os.path.join(self.dir, "team_rules.md")
        for payload in ({"rules": [], "stack": []}, []):
            code, out, err = self.run_main(["--from-json", write_json(self.dir, payload),
                                            "--space", "demo", "--out", out_path])
            self.assertEqual(code, 0, err)
            with open(out_path, encoding="utf-8") as f:
                text = f.read()
            self.assertEqual(len(text.splitlines()), 1)
            self.assertIn("共 0 条", text)
            self.assertIn("共 0 条", out)

    def test_bare_list_and_multiline_content(self):
        payload = [{"scope": "global", "title": "多行\n标题", "content": "第一行\n第二行  有  空格",
                    "status": "active", "updated_at": "2026-01-02T03:04:05"}]
        text = etr.export_offline(write_json(self.dir, payload), "demo", space_only=False)
        self.assertEqual(text.splitlines()[1], "- **多行 标题**：第一行 第二行 有 空格（更新 2026-01-02）")

    def test_default_out_is_cwd_team_rules(self):
        cwd = os.getcwd()
        try:
            os.chdir(self.dir)
            code, _, err = self.run_main(["--from-json", write_json(self.dir, RULES_RESPONSE), "--space", "demo"])
            self.assertEqual(code, 0, err)
            self.assertTrue(os.path.isfile(os.path.join(self.dir, "team_rules.md")))
        finally:
            os.chdir(cwd)

    def test_offline_needs_space(self):
        code, _, err = self.run_main(["--from-json", write_json(self.dir, RULES_RESPONSE)])
        self.assertEqual(code, 2)
        self.assertIn("--space", err)

    def test_bad_json_files(self):
        bad = os.path.join(self.dir, "bad.json")
        with open(bad, "w", encoding="utf-8") as f:
            f.write("{not json")
        for p in (bad, os.path.join(self.dir, "nope.json"),
                  write_json(self.dir, {"nope": 1})):
            code, _, err = self.run_main(["--from-json", p, "--space", "demo"])
            self.assertEqual(code, 2)
            self.assertTrue(err.startswith("[error] "))

    # 在线路径：全程打桩，不出网、不读真实令牌文件 ----

    def test_online_request_carries_token_header(self):
        seen = {}

        def fake_urlopen(req, timeout=None):
            seen["header"] = req.get_header("X-shutong-key")
            seen["url"] = req.full_url
            seen["timeout"] = timeout
            return io.BytesIO(json.dumps(RULES_RESPONSE).encode("utf-8"))

        old = etr.open_no_redirect
        etr.open_no_redirect = fake_urlopen
        try:
            payload = etr.fetch_rules("http://kernel.test:1/", "demo", FAKE_TOKEN)
        finally:
            etr.open_no_redirect = old
        self.assertEqual(seen["header"], FAKE_TOKEN)
        self.assertEqual(seen["url"], "http://kernel.test:1/api/v2/rules?space=demo")
        self.assertEqual(payload["rules"][0]["id"], "r3")

    def test_online_output_and_log_have_no_token(self):
        out_path = os.path.join(self.dir, "team_rules.md")

        def fake_urlopen(req, timeout=None):
            return io.BytesIO(json.dumps(RULES_RESPONSE).encode("utf-8"))

        old_open, old_token = etr.open_no_redirect, etr.read_token
        etr.open_no_redirect = fake_urlopen
        etr.read_token = lambda path=None: FAKE_TOKEN
        try:
            code, out, err = self.run_main([
                "--space", "demo", "--out", out_path, "--kernel", "http://kernel.test:1"])
        finally:
            etr.open_no_redirect, etr.read_token = old_open, old_token
        self.assertEqual(code, 0, err)
        with open(out_path, encoding="utf-8") as f:
            text = f.read()
        self.assertNotIn("全局规则", text)
        self.assertNotIn(FAKE_TOKEN, text)
        self.assertNotIn(FAKE_TOKEN, out)
        self.assertNotIn(FAKE_TOKEN, err)
        self.assertNotIn("--token", " ".join(etr.parse_args(["--space", "demo"]).__dict__.keys()))

    def test_online_error_message_has_no_token(self):
        def fake_urlopen(req, timeout=None):
            raise etr.urllib.error.HTTPError(req.full_url, 401, "Unauthorized", {}, None)

        old_open, old_token = etr.open_no_redirect, etr.read_token
        etr.open_no_redirect = fake_urlopen
        etr.read_token = lambda path=None: FAKE_TOKEN
        try:
            code, out, err = self.run_main(["--space", "demo", "--out", os.path.join(self.dir, "t.md")])
        finally:
            etr.open_no_redirect, etr.read_token = old_open, old_token
        self.assertEqual(code, 2)
        self.assertIn("HTTP 401", err)
        self.assertNotIn(FAKE_TOKEN, err)
        self.assertNotIn(FAKE_TOKEN, out)
        self.assertFalse(os.path.exists(os.path.join(self.dir, "t.md")))

    def test_read_token_with_fake_file_only(self):
        fake_file = os.path.join(self.dir, "cli_token")
        self.assertIsNotNone(fake_file)
        with open(fake_file, "w", encoding="utf-8") as f:
            f.write("  %s\n" % FAKE_TOKEN)
        self.assertEqual(etr.read_token(fake_file), FAKE_TOKEN)
        with open(fake_file, "w", encoding="utf-8") as f:
            f.write("\n")
        with self.assertRaises(etr.ExportError):
            etr.read_token(fake_file)
        with self.assertRaises(etr.ExportError) as cm:
            etr.read_token(os.path.join(self.dir, "missing_token"))
        self.assertIn("cli_token", str(cm.exception))
        self.assertNotIn(FAKE_TOKEN, str(cm.exception))

    def test_env_token_file_is_used(self):
        """环境变量 SHUTONG_TOKEN_FILE 指向的临时令牌文件生效（不读真实令牌）。"""
        fake_file = os.path.join(self.dir, "cli_token")
        with open(fake_file, "w", encoding="utf-8") as f:
            f.write(FAKE_TOKEN)
        old = os.environ.get(etr.TOKEN_FILE_ENV)
        os.environ[etr.TOKEN_FILE_ENV] = fake_file
        try:
            self.assertEqual(etr.read_token(), FAKE_TOKEN)
        finally:
            if old is None:
                del os.environ[etr.TOKEN_FILE_ENV]
            else:
                os.environ[etr.TOKEN_FILE_ENV] = old

    def test_redirect_refused_end_to_end(self):
        """第一个服务回 302 指向第二个：脚本不跟随、第二个服务零请求、非零退出、有可读错误。"""
        second = _Server()
        first = _Server(status=302, location=second.url())
        try:
            token_file = os.path.join(self.dir, "cli_token")
            with open(token_file, "w", encoding="utf-8") as f:
                f.write(FAKE_TOKEN)
            out_path = os.path.join(self.dir, "team_rules.md")
            env = dict(os.environ)
            env[etr.TOKEN_FILE_ENV] = token_file
            env.pop("http_proxy", None)
            env.pop("https_proxy", None)
            env.pop("HTTP_PROXY", None)
            env.pop("HTTPS_PROXY", None)
            env.pop("all_proxy", None)
            env.pop("ALL_PROXY", None)
            proc = subprocess.run(
                [sys.executable, "-I", os.path.join(os.path.dirname(os.path.abspath(__file__)),
                                                    "export_team_rules.py"),
                 "--space", "demo", "--kernel", "http://127.0.0.1:%d" % first.port,
                 "--out", out_path],
                env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            out = proc.stdout.decode("utf-8")
            err = proc.stderr.decode("utf-8")
            self.assertEqual(len(first.requests), 1, first.requests)
            self.assertEqual(second.requests, [], second.requests)
            self.assertEqual(proc.returncode, 2, err)
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("302", err)
            self.assertIn(second.url(), err)
            self.assertTrue(err.startswith("[error] "), err)
            self.assertNotIn("Traceback", err)
            self.assertNotIn(FAKE_TOKEN, err + out)
            self.assertFalse(os.path.exists(out_path))
        finally:
            first.close()
            second.close()

    def test_redirect_error_carries_code_and_target(self):
        """打桩：302 响应到达重定向处理器即被拒，异常是 ExportError、带状态码与目标地址。"""
        import email
        import urllib.response
        from urllib.request import HTTPRedirectHandler, build_opener

        class Fake302(HTTPRedirectHandler):
            def http_open(self, req):
                hdrs = email.message.Message()
                hdrs["Location"] = "http://other.test:2/x"
                resp = urllib.response.addinfourl(io.BytesIO(b""), hdrs, req.full_url, 302)
                resp.msg = "Moved"
                return resp

        # 与 open_no_redirect 同一套 opener，只把真正出网的 http 打开器换成假 302 响应
        opener = build_opener(etr.NoRedirectHandler)
        opener.handle_open["http"] = []
        opener.add_handler(Fake302())
        req = urllib.request.Request("http://kernel.test:1/api/v2/rules?space=demo",
                                     headers={etr.TOKEN_HEADER: FAKE_TOKEN})
        with warnings.catch_warnings(), self.assertRaises(etr.ExportError) as cm:
            warnings.simplefilter("ignore", ResourceWarning)  # 假响应的 fp 由下面的 fp.close() 关闭
            opener.open(req, timeout=5)
        self.assertIsInstance(cm.exception, etr.RedirectRefusedError)
        self.assertEqual(cm.exception.code, 302)
        self.assertNotIn(FAKE_TOKEN, str(cm.exception))
        self.assertIn("302", str(cm.exception))
        self.assertIn("http://other.test:2/x", str(cm.exception))

    def test_help_mentions_no_token_arg(self):
        out = io.StringIO()
        with contextlib.redirect_stdout(out), self.assertRaises(SystemExit):
            etr.parse_args(["--help"])
        self.assertNotIn("token", out.getvalue())


if __name__ == "__main__":
    unittest.main(verbosity=2)
