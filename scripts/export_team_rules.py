#!/usr/bin/env python3
"""export_team_rules.py — 把书童某空间生效的规则栈导出成 team_rules.md 快照。

用途：CI 评审加载 team_rules.md 拼进系统提示词，使 CI 评审
跟随书童规则栈的现行版本；权威来源是书童内核的 guidance_rules 表。

用法：
    python3 scripts/export_team_rules.py --space <空间 id> [--out <文件>]
                                        [--kernel <地址>]
    python3 scripts/export_team_rules.py --from-json <保存的规则 JSON> [--space <空间 id>] [--out <文件>]

数据来源：GET {kernel}/api/v2/rules?space={space}
    响应 {"rules": [{id,scope,space_id,kind,title,content,status,confidence,evidence,
                     updated_at,outcomes}], "stack": [...]}（见 apps/kernel/src/api_rules.rs
    的 rules_api）。只取 status='active' 的规则，按 scope, updated_at 排序。

令牌：从 ~/.shutong/cli_token 读（环境变量 SHUTONG_TOKEN_FILE 可指向别的令牌文件，供测试用），
只进请求头 x-shutong-key；不回显、不进日志、不进命令行参数。--from-json 离线模式不读令牌、不走网络。
重定向：内核返回 3xx 时拒绝跟随（跟随会把令牌请求头带到别的地址），直接报错退出。

仅用标准库，兼容 python 3.9。
"""
import argparse
import datetime
import json
import os
import re
import sys
import tempfile
import urllib.error
import urllib.parse
import urllib.request
from urllib.request import HTTPRedirectHandler, build_opener

DEFAULT_KERNEL = "http://127.0.0.1:8431"
DEFAULT_OUT = "team_rules.md"
TOKEN_FILE = os.path.join("~", ".shutong", "cli_token")
TOKEN_FILE_ENV = "SHUTONG_TOKEN_FILE"
TOKEN_HEADER = "x-shutong-key"
MAX_BODY_BYTES = 20 * 1024 * 1024


class ExportError(Exception):
    """导出失败（消息可直接给用户看，不含令牌）。"""


class RedirectRefusedError(ExportError):
    """内核返回 3xx 重定向；拒绝跟随（令牌请求头不能带到别的地址）。"""

    def __init__(self, code, target):
        super().__init__(
            "书童内核返回重定向 HTTP %d → %s；已拒绝跟随（避免令牌请求头被带到其他地址），"
            "请用 --kernel 直接指向真正的内核地址" % (code, target))
        self.code = code
        self.target = target


class NoRedirectHandler(HTTPRedirectHandler):
    """任何 3xx 都不跟随：raise RedirectRefusedError（带状态码与目标地址）。"""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        try:
            if fp is not None:
                fp.close()  # 重定向响应体不再读，及时释放连接
        except OSError:
            pass
        raise RedirectRefusedError(code, newurl)


def open_no_redirect(req, timeout=None):
    """urlopen 的替代：不跟随重定向。"""
    return build_opener(NoRedirectHandler).open(req, timeout=timeout)


def read_token(path=None):
    """读 CLI 令牌文件；不存在/为空时抛 ExportError 并给出提示。"""
    p = os.path.expanduser(path or os.environ.get(TOKEN_FILE_ENV) or TOKEN_FILE)
    if not os.path.isfile(p):
        raise ExportError(
            "未找到书童 CLI 令牌文件 %s；请先在本机登录书童（生成 cli_token），"
            "或改用 --from-json 离线模式。" % os.path.join("~", ".shutong", "cli_token")
        )
    with open(p, "r", encoding="utf-8") as f:
        token = f.read().strip()
    if not token:
        raise ExportError("书童 CLI 令牌文件为空：%s" % os.path.join("~", ".shutong", "cli_token"))
    return token


def fetch_rules(kernel, space, token, timeout=30):
    """GET {kernel}/api/v2/rules?space={space}，返回解析后的 JSON 对象。"""
    url = kernel.rstrip("/") + "/api/v2/rules?" + urllib.parse.urlencode({"space": space})
    req = urllib.request.Request(url, headers={TOKEN_HEADER: token, "Accept": "application/json"})
    try:
        with open_no_redirect(req, timeout=timeout) as resp:
            body = resp.read(MAX_BODY_BYTES + 1)
    except urllib.error.HTTPError as e:
        raise ExportError("书童内核返回 HTTP %s（规则列表接口；请检查令牌与空间 id）" % e.code)
    except urllib.error.URLError as e:
        raise ExportError("连不上书童内核 %s：%s" % (kernel, getattr(e, "reason", e)))
    except OSError as e:
        raise ExportError("请求书童内核失败：%s" % e)
    if len(body) > MAX_BODY_BYTES:
        raise ExportError("规则列表响应过大（超过 20MB）")
    try:
        return json.loads(body.decode("utf-8"))
    except (ValueError, UnicodeDecodeError):
        raise ExportError("规则列表响应不是合法 JSON")


def load_rules_payload(payload):
    """从接口响应（{"rules":[...]}）或裸规则数组里取出规则列表。"""
    if isinstance(payload, list):
        return payload
    if isinstance(payload, dict):
        rules = payload.get("rules")
        if isinstance(rules, list):
            return rules
    raise ExportError("规则 JSON 形状不符：应为 {\"rules\": [...]} 或规则数组")


def active_rules(rules, space_only=True, space=None):
    """只取 status='active' 且 title/content 为文本的规则，按 (scope, updated_at) 稳定排序。

    space_only=True 时只留该空间自己这一层（scope='space'），不带 global / owner 层——
    导出团队公开快照时应当这样导出：全局层通常包含个人配置、身份偏好与本机路径等信息，
    不应随单空间快照外发。"""
    kept = []
    for r in rules:
        if not isinstance(r, dict) or r.get("status") != "active":
            continue
        title, content = r.get("title"), r.get("content")
        if not isinstance(title, str) or not isinstance(content, str):
            continue
        scope = r.get("scope") if isinstance(r.get("scope"), str) else ""
        if scope == "space":
            if space is not None and r.get("space_id") != space:
                continue
        elif space_only or scope not in {"owner", "global"}:
            continue
        updated = r.get("updated_at") if isinstance(r.get("updated_at"), str) else ""
        kept.append((scope, updated, title, content))
    kept.sort(key=lambda t: (t[0], t[1]))
    return kept


_HOME_PATH_RE = re.compile(r"(?:/(?:Users|home)/|[a-z]:[\\/]Users[\\/])[^/\\\s\"'`，。；）]+", re.I)


def _one_line(text):
    """多行文本压成一行（保证一条规则占一行，加载侧按行首 `- ` 计数）；
    规则正文里的本机家目录路径（/Users/<用户名>/…）统一写成 ~——快照是要拷到别的仓库去的。"""
    return _HOME_PATH_RE.sub("~", " ".join(text.split()))


def render_markdown(rows, space, exported_at=None, space_only=True):
    """生成快照 Markdown：首行注释标记，随后每条一行。"""
    stamp = exported_at or datetime.datetime.now().strftime("%Y-%m-%d %H:%M")
    only = " · 仅空间层" if space_only else ""
    lines = ["<!-- 书童规则栈快照 · 空间 %s · %s%s · 共 %d 条 -->" % (space, stamp, only, len(rows))]
    for _scope, updated, title, content in rows:
        lines.append("- **%s**：%s（更新 %s）" % (_one_line(title), _one_line(content), updated[:10]))
    return "\n".join(lines) + "\n"


def write_snapshot(text, out):
    """写到 --out；未指定则写当前目录 team_rules.md。返回实际路径。"""
    path = out or DEFAULT_OUT
    with tempfile.NamedTemporaryFile("w", encoding="utf-8", dir=os.path.dirname(os.path.abspath(path)),
                                     delete=False) as f:
        try:
            f.write(text)
            f.close()
            os.replace(f.name, path)
        finally:
            if os.path.exists(f.name):
                os.unlink(f.name)
    return os.path.abspath(path)


def export_offline(json_path, space, space_only=True):
    """离线模式：从保存的规则 JSON 生成快照文本（不走网络、不读令牌）。"""
    try:
        with open(json_path, "r", encoding="utf-8") as f:
            payload = json.load(f)
    except OSError as e:
        raise ExportError("读不了规则 JSON 文件：%s" % e)
    except ValueError as e:
        raise ExportError("规则 JSON 文件不是合法 JSON：%s" % e)
    return render_markdown(active_rules(load_rules_payload(payload), space_only, space), space, space_only=space_only)


def export_online(kernel, space, space_only=True):
    """在线模式：带令牌拉规则列表并生成快照文本。"""
    token = read_token()
    payload = fetch_rules(kernel, space, token)
    return render_markdown(active_rules(load_rules_payload(payload), space_only, space), space, space_only=space_only)


def parse_args(argv=None):
    ap = argparse.ArgumentParser(description="导出书童规则栈快照 team_rules.md")
    ap.add_argument("--space", default="", help="空间 id（在线模式必填）")
    ap.add_argument("--out", default="", help="输出文件（缺省 team_rules.md）")
    ap.add_argument("--kernel", default=DEFAULT_KERNEL, help="书童内核地址（缺省 %s）" % DEFAULT_KERNEL)
    ap.add_argument("--from-json", default="", help="离线模式：从保存的规则 JSON 生成，不走网络")
    scope = ap.add_mutually_exclusive_group()
    scope.add_argument("--space-only", action="store_true", help="只导出指定空间的规则（默认）")
    scope.add_argument("--include-global", dest="space_only", action="store_false",
                       help="额外包含全局和个人层，仅供本地使用")
    ap.set_defaults(space_only=True)
    return ap.parse_args(argv)


def main(argv=None):
    args = parse_args(argv)
    try:
        if not args.space:
            raise ExportError("缺少 --space <空间 id>（离线模式也需要，用于快照首行标记）")
        if args.from_json:
            text = export_offline(args.from_json, args.space, args.space_only)
        else:
            text = export_online(args.kernel, args.space, args.space_only)
        path = write_snapshot(text, args.out)
    except ExportError as e:
        print("[error] %s" % e, file=sys.stderr)
        return 2
    except OSError as e:
        print("[error] 写快照文件失败：%s" % e, file=sys.stderr)
        return 2
    print("已导出团队规则快照：%s（共 %d 条，空间 %s%s）"
          % (path, count_snapshot_rules(text), args.space, "，仅空间层" if args.space_only else ""))
    return 0


def count_snapshot_rules(text):
    """快照文本里的规则条数（行首 `- ` 的行数）。"""
    return sum(1 for ln in text.splitlines() if ln.startswith("- "))


if __name__ == "__main__":
    sys.exit(main())
