#!/usr/bin/env python3
"""Generate docs/API-INVENTORY.md directly from apps/kernel/src/lib.rs and crates/shutong-client/src/mcp_tools.rs."""

from __future__ import annotations

import re
from collections import defaultdict
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LIB_RS = ROOT / "apps/kernel/src/lib.rs"
AUTH_RS = ROOT / "apps/kernel/src/auth.rs"
MCP_TOOLS_RS = ROOT / "crates/shutong-client/src/mcp_tools.rs"
UI_DIR = ROOT / "desktop/ui/src"
CLI_DIR = ROOT / "apps/cli/src"
OUT_MD = ROOT / "docs/API-INVENTORY.md"

CONST_PATHS = {
    "REMOTE_PAIR_GENERATE_PATH": "/api/v2/remote_pair",
    "REMOTE_PAIR_REDEEM_PATH": "/api/v2/remote_pair/redeem",
}


TEST_UI_SUFFIXES = (".test.ts", ".test.tsx", ".spec.ts", ".spec.tsx")


def strip_rust_cfg_test(src: str) -> str:
    """Remove items annotated with #[cfg(test)] so test routes/strings are not counted."""
    out: list[str] = []
    i = 0
    n = len(src)
    attr_re = re.compile(r"#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]")
    while i < n:
        m = attr_re.search(src, i)
        if not m:
            out.append(src[i:])
            break
        out.append(src[i : m.start()])
        j = m.end()
        # Skip whitespace and additional attributes before the annotated item
        while j < n:
            while j < n and src[j].isspace():
                j += 1
            if src.startswith("#[", j):
                end_attr = src.find("]", j)
                if end_attr == -1:
                    break
                j = end_attr + 1
                continue
            break
        # Find the item terminator: either balanced { ... } or ';'
        in_str = False
        esc = False
        in_line_comment = False
        in_block_comment = False
        depth = 0
        saw_brace = False
        while j < n:
            ch = src[j]
            nxt = src[j + 1] if j + 1 < n else ""
            if in_line_comment:
                if ch == "\n":
                    in_line_comment = False
            elif in_block_comment:
                if ch == "*" and nxt == "/":
                    in_block_comment = False
                    j += 1
            elif in_str:
                if esc:
                    esc = False
                elif ch == "\\":
                    esc = True
                elif ch == '"':
                    in_str = False
            else:
                if ch == "/" and nxt == "/":
                    in_line_comment = True
                    j += 1
                elif ch == "/" and nxt == "*":
                    in_block_comment = True
                    j += 1
                elif ch == '"':
                    in_str = True
                elif ch == "{":
                    saw_brace = True
                    depth += 1
                elif ch == "}":
                    depth -= 1
                    if saw_brace and depth == 0:
                        j += 1
                        break
                elif ch == ";" and not saw_brace:
                    j += 1
                    break
            j += 1
        i = j
    return "".join(out)


def is_ui_source_file(path: Path) -> bool:
    if not path.is_file():
        return False
    name = path.name
    if any(name.endswith(suf) for suf in TEST_UI_SUFFIXES):
        return False
    return path.suffix in (".ts", ".tsx", ".js", ".jsx", ".mjs", ".css", ".html")


def extract_router_block(src: str) -> str:
    clean = strip_rust_cfg_test(src)
    start = clean.index("let app = axum::Router::new()")
    end = clean.index(".fallback(fallback_empty)", start)
    return clean[start:end]


def find_duplicate_routes(entries: list[tuple[str, str, str]]) -> list[tuple[str, str]]:
    """Return sorted duplicate (METHOD, path) keys from parsed (method, path, handler) rows."""
    seen: set[tuple[str, str]] = set()
    dups: set[tuple[str, str]] = set()
    for method, path, _ in entries:
        key = (method, path)
        if key in seen:
            dups.add(key)
        seen.add(key)
    return sorted(dups)


def collect_ui_corpus(ui_dir: Path) -> str:
    parts: list[str] = []
    for p in sorted(ui_dir.rglob("*")):
        if is_ui_source_file(p):
            parts.append(p.read_text(errors="ignore"))
    return "\n".join(parts)


def collect_cli_corpus(cli_dir: Path) -> str:
    parts: list[str] = []
    for p in sorted(cli_dir.rglob("*.rs")):
        parts.append(strip_rust_cfg_test(p.read_text(errors="ignore")))
    return "\n".join(parts)


def parse_routes(block: str) -> list[tuple[str, str]]:
    """Parse every .route(<path>, <expr>) using balanced parentheses."""
    out: list[tuple[str, str]] = []
    idx = 0
    while True:
        pos = block.find(".route(", idx)
        if pos == -1:
            break
        cur = pos + len(".route(")
        depth = 1
        in_str = False
        esc = False
        while cur < len(block) and depth > 0:
            ch = block[cur]
            if in_str:
                if esc:
                    esc = False
                elif ch == "\\":
                    esc = True
                elif ch == '"':
                    in_str = False
            else:
                if ch == '"':
                    in_str = True
                elif ch == "(":
                    depth += 1
                elif ch == ")":
                    depth -= 1
            cur += 1
        inner = block[pos + len(".route(") : cur - 1].strip()
        # Split top-level comma between path and handler chain
        split_at = None
        d = 0
        in_s = False
        e = False
        for i, c in enumerate(inner):
            if in_s:
                if e:
                    e = False
                elif c == "\\":
                    e = True
                elif c == '"':
                    in_s = False
            else:
                if c == '"':
                    in_s = True
                elif c in "({[":
                    d += 1
                elif c in ")}]":
                    d -= 1
                elif c == "," and d == 0:
                    split_at = i
                    break
        assert split_at is not None, f"Cannot parse route args: {inner}"
        raw_path = inner[:split_at].strip()
        handler_expr = " ".join(inner[split_at + 1 :].split())
        if raw_path.startswith('"') and raw_path.endswith('"'):
            path = raw_path[1:-1]
        else:
            path = CONST_PATHS[raw_path]
        out.append((path, handler_expr))
        idx = cur
    return out


def parse_methods_handlers(expr: str) -> list[tuple[str, str]]:
    pairs = re.findall(r"\b(get|post|put|delete|patch|any)\(([^)]+)\)", expr)
    if not pairs:
        if "|| async" in expr:
            return [("GET", "inline redirect")]
        return [("ANY", expr[:40])]
    res: list[tuple[str, str]] = []
    for m, h in pairs:
        h_clean = h.strip()
        if h_clean.startswith("||"):
            h_clean = "inline handler"
        res.append((m.upper(), h_clean))
    return res


def classify(path: str) -> str:
    if path.startswith("/remote") or path.startswith("/api/v2/remote"):
        return "远程访问与身份配对"
    if path.startswith("/api/sync"):
        return "多端双向同步"
    if path.startswith("/api/v2/spaces") or path.startswith("/api/spaces"):
        return "空间管理"
    if path.startswith("/api/v2/sessions") or "session" in path:
        return "会话采集与检索"
    if (
        "graph" in path
        or "wiki" in path
        or "entit" in path
        or "ontology" in path
        or "crystal" in path
        or "insight" in path
        or "topic" in path
    ):
        return "知识图谱、Wiki 与结晶"
    if (
        "search" in path
        or "recall" in path
        or path == "/api/v2/fs"
        or "index" in path
        or "tree" in path
        or "evidence" in path
        or "claims" in path
        or "impact" in path
        or "context/" in path
    ):
        return "检索、上下文与核查"
    if (
        "memor" in path
        or "remember" in path
        or "pending" in path
        or "flag" in path
        or "review" in path
        or "adjudicat" in path
        or "rule" in path
        or "improve" in path
        or "forget" in path
        or "follow_up" in path
        or "link" in path
    ):
        return "记忆、规则与审裁"
    if "source" in path or "doc" in path or "ingest" in path or "extract" in path or "chunk" in path or "artifact" in path or "corpus" in path or "export" in path or "import" in path:
        return "语料、文档与导入导出"
    if "queue" in path or "agent" in path or "automation" in path or "skill" in path or "briefing" in path:
        return "队列、Agent、自动化与简报"
    return "系统、认证、模型与基建"


def main() -> None:
    lib_text = LIB_RS.read_text()
    block = extract_router_block(lib_text)
    raw_routes = parse_routes(block)

    mcp_text = MCP_TOOLS_RS.read_text()
    mcp_tools = re.findall(
        r'\(\s*"([a-z0-9_]+)"\s*,\s*"((?:GET|POST|PUT|DELETE) [^"]+)"\s*,\s*r#"',
        mcp_text,
    )
    mcp_by_ep: dict[str, list[str]] = defaultdict(list)
    for tname, ep in mcp_tools:
        method, path = ep.split(" ", 1)
        mcp_by_ep[f"{method} {path}"].append(tname)

    ui_corpus = collect_ui_corpus(UI_DIR)
    cli_corpus = collect_cli_corpus(CLI_DIR)

    def consumers(method: str, path: str) -> str:
        used: list[str] = []
        stem = path.split("{", 1)[0].rstrip("/")
        if stem and (stem in ui_corpus or (path in ui_corpus)):
            used.append("UI")
        if f"{method} {path}" in mcp_by_ep:
            used.append("MCP")
        if stem and (stem in cli_corpus or path in cli_corpus):
            used.append("CLI")
        if path in ("/mcp", "/skill.md", "/docs", "/docs/", "/remote", "/remote/", "/remote/{file}", "/updater/latest.json", "/updater/{file}", "/"):
            if "基建" not in used:
                used.append("入口/基建")
        return " + ".join(used) if used else "内部/预留"

    flat_entries: list[tuple[str, str, str]] = []
    grouped: dict[str, list[tuple[str, str, str, str]]] = defaultdict(list)
    total_rows = 0
    for path, expr in raw_routes:
        sec = classify(path)
        for method, handler in parse_methods_handlers(expr):
            flat_entries.append((method, path, handler))
            grouped[sec].append((method, path, handler, consumers(method, path)))
            total_rows += 1

    duplicates = find_duplicate_routes(flat_entries)
    if duplicates:
        dup_list = ", ".join(f"{m} {p}" for m, p in duplicates)
        raise SystemExit(f"Duplicate routes detected: {dup_list}")

    section_order = [
        "检索、上下文与核查",
        "记忆、规则与审裁",
        "知识图谱、Wiki 与结晶",
        "语料、文档与导入导出",
        "会话采集与检索",
        "空间管理",
        "队列、Agent、自动化与简报",
        "远程访问与身份配对",
        "多端双向同步",
        "系统、认证、模型与基建",
    ]

    lines = [
        "# HTTP API 接口清单",
        "",
        "> 本文档由 `scripts/gen_api_inventory.py` 自动从 `apps/kernel/src/lib.rs` 路由表与 `crates/shutong-client/src/mcp_tools.rs` 提取生成。",
        "",
        f"- **`.route(...)` 注册数**：**{len(raw_routes)}**",
        f"- **方法 × 路径总行数**：**{total_rows}**（同一路径支持多个 HTTP 方法时分列）",
        f"- **MCP 工具映射数**：**{len(mcp_tools)}**（详见文末 MCP 映射表与 [MCP-RUST-DESIGN.md](MCP-RUST-DESIGN.md)）",
        "- **默认监听地址**：`http://127.0.0.1:8431`（可通过 `ST_KERNEL_PORT` / `ST_KERNEL_BIND` 覆盖）",
        "- **鉴权策略**：除前端静态壳（`/ui/*`）、登录初始化入口（`/api/auth/status`、`/api/auth/init`、`/api/auth/login`）、一次性配对兑换、`/updater/*` 与本地 `/docs` 外，全部接口默认校验 `x-shutong-key` / 会话凭据。",
        "",
    ]

    for sec in section_order:
        rows = grouped.get(sec, [])
        if not rows:
            continue
        lines.append(f"## {sec}（{len(rows)}）")
        lines.append("")
        lines.append("| 方法 | 路径 | 处理函数 | 已知消费方 |")
        lines.append("|---|---|---|---|")
        for method, path, handler, cons in rows:
            lines.append(f"| `{method}` | `{path}` | `{handler}` | {cons} |")
        lines.append("")

    lines.extend([
        f"## MCP 工具映射表（{len(mcp_tools)} 工具）",
        "",
        "| # | MCP 工具名 | 代理端点 |",
        "|---|---|---|",
    ])
    for i, (tname, ep) in enumerate(mcp_tools, 1):
        lines.append(f"| {i} | `{tname}` | `{ep}` |")
    lines.append("")

    OUT_MD.write_text("\n".join(lines), encoding="utf-8")
    print(f"Generated {OUT_MD}: {len(raw_routes)} routes, {total_rows} method rows, {len(mcp_tools)} MCP tools.")


if __name__ == "__main__":
    main()
