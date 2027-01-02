#!/usr/bin/env python3
"""Backend i18n regression guard for Rust source files.

Scans guarded Rust files for non-comment string literals containing CJK
characters (U+4E00..U+9FFF), excluding:
  - line comments (//...) and nested block comments (/*...*/)
  - #[cfg(test)] items/modules
  - explicit bilingual translation calls where the CJK string is the 2nd
    (Chinese) argument of tr("...", "..."), t("...", "..."),
    i18n::t("...", "..."), crate::i18n::t("...", "..."), or SKILLS_MD_ZH
  - narrow, documented file-specific allowlists (e.g. backup log parser
    matchers in desktop/src-tauri/src/upgrade.rs and JSON schema "example"
    payloads in crates/shutong-client/src/mcp_tools.rs)
"""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path
from typing import NamedTuple

CJK_RE = re.compile(r"[\u4e00-\u9fff]")
CFG_TEST_RE = re.compile(r"#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]")

DEFAULT_GUARDED_FILES = [
    "crates/shutong-client/src/mcp_tools.rs",
    "apps/kernel/src/prompts.rs",
    "desktop/src-tauri/src/lib.rs",
    "desktop/src-tauri/src/upgrade.rs",
]

# Narrow allowlist for:
# 1. Backup-log parser matchers in upgrade.rs that parse Chinese log lines
#    emitted by scripts/backup_shutong.py.
# 2. Legacy runtime error strings in mcp_tools.rs (including contract-pinned
#    test messages) pending translation; any new CJK literal still fails.
ALLOWED_LITERALS_BY_FILE: dict[str, set[str]] = {
    "desktop/src-tauri/src/upgrade.rs": {
        "kernel 归档做好",
        "daily 归档做好",
        "语料",
        "run 开始",
        "备份失败",
    },
    "crates/shutong-client/src/mcp_tools.rs": {
        "远端 {status}: {}",
        "远端不可达（{base}）: {e}",
        "该身份未配置可访问空间，知识面工具不可用",
        "空间 {requested} 不在该身份可访问范围（允许: {}）",
        "空间 {s} 不在该身份可访问范围（允许: {}）",
        "未知端点: {path}",
        "未知工具: {name}",
        "该工具不在 core 档，需 full 档",
        "只读身份不可调用写工具: {name}",
        "工具 {name} 暂不支持空间隔离（全库查询），身份作用域内不可用",
        "内核不可达: {e}",
    },
}

BILINGUAL_CALLEES: set[tuple[str, ...]] = {
    ("tr",),
    ("t",),
    ("i18n", "t"),
    ("crate", "i18n", "t"),
}


class Token(NamedTuple):
    kind: str  # "IDENT", "COLONCOLON", "PUNCT", "STRING"
    value: str
    line: int


def _skip_line_comment(source: str, i: int) -> int:
    nl = source.find("\n", i + 2)
    return len(source) if nl == -1 else nl + 1


def _skip_block_comment(source: str, i: int) -> int:
    n = len(source)
    depth = 1
    i += 2
    while i < n and depth > 0:
        if source.startswith("/*", i):
            depth += 1
            i += 2
        elif source.startswith("*/", i):
            depth -= 1
            i += 2
        else:
            i += 1
    return i


def _try_scan_raw_string(source: str, i: int) -> tuple[str, int] | None:
    """Scan r"...", r#"..."#, br#"..."#, cr#"..."# starting at i."""
    n = len(source)
    j = i
    if j < n and source[j] in ("b", "c"):
        j += 1
    if j >= n or source[j] != "r":
        return None
    j += 1
    hashes = 0
    while j < n and source[j] == "#":
        hashes += 1
        j += 1
    if j >= n or source[j] != '"':
        return None
    j += 1
    content_start = j
    closing = '"' + ("#" * hashes)
    end_idx = source.find(closing, j)
    if end_idx == -1:
        return source[content_start:], n
    return source[content_start:end_idx], end_idx + len(closing)


def _scan_quoted_string(source: str, i: int) -> tuple[str, int]:
    """Scan "..." (or b"..." / c"...") starting at i."""
    n = len(source)
    if source[i] in ("b", "c"):
        i += 1
    assert source[i] == '"'
    i += 1
    chars: list[str] = []
    while i < n:
        ch = source[i]
        if ch == "\\":
            if i + 1 < n:
                chars.append(source[i : i + 2])
                i += 2
            else:
                i += 1
        elif ch == '"':
            return "".join(chars), i + 1
        else:
            chars.append(ch)
            i += 1
    return "".join(chars), n


def _try_skip_char_literal(source: str, i: int) -> int | None:
    """Skip char literals ('a', '\\'', '\\u{...}', b'a') without eating lifetimes."""
    n = len(source)
    j = i
    if j < n and source[j] == "b":
        j += 1
    if j >= n or source[j] != "'":
        return None
    if j + 1 >= n:
        return None
    if source[j + 1] == "\\":
        k = j + 2
        while k < n and source[k] != "'" and source[k] != "\n":
            k += 1
        if k < n and source[k] == "'":
            return k + 1
        return None
    if j + 2 < n and source[j + 2] == "'" and source[j + 1] != "\n":
        return j + 3
    return None


def _skip_cfg_test_item(source: str, i: int) -> int:
    """Skip a #[cfg(test)] item (module, function, or statement)."""
    n = len(source)
    brace_depth = 0
    seen_brace = False
    while i < n:
        if source.startswith("//", i):
            i = _skip_line_comment(source, i)
            continue
        if source.startswith("/*", i):
            i = _skip_block_comment(source, i)
            continue
        raw = _try_scan_raw_string(source, i)
        if raw is not None:
            i = raw[1]
            continue
        if source[i] == '"' or (source[i] in ("b", "c") and i + 1 < n and source[i + 1] == '"'):
            _, i = _scan_quoted_string(source, i)
            continue
        char_end = _try_skip_char_literal(source, i)
        if char_end is not None:
            i = char_end
            continue
        ch = source[i]
        if ch == "{":
            brace_depth += 1
            seen_brace = True
        elif ch == "}":
            if seen_brace:
                brace_depth -= 1
                if brace_depth <= 0:
                    return i + 1
        elif ch == ";" and not seen_brace:
            return i + 1
        i += 1
    return n


def tokenize_rust_prod(source: str) -> list[Token]:
    """Tokenize non-comment, non-#[cfg(test)] Rust source."""
    tokens: list[Token] = []
    n = len(source)
    i = 0
    line = 1

    def advance_lines(start: int, end: int) -> int:
        return source.count("\n", start, end)

    while i < n:
        ch = source[i]

        if ch == "\n":
            line += 1
            i += 1
            continue
        if ch.isspace():
            i += 1
            continue

        if source.startswith("//", i):
            nxt = _skip_line_comment(source, i)
            line += advance_lines(i, nxt)
            i = nxt
            continue

        if source.startswith("/*", i):
            nxt = _skip_block_comment(source, i)
            line += advance_lines(i, nxt)
            i = nxt
            continue

        if ch == "#":
            m = CFG_TEST_RE.match(source, i)
            if m:
                nxt = _skip_cfg_test_item(source, m.end())
                line += advance_lines(i, nxt)
                i = nxt
                continue

        raw = _try_scan_raw_string(source, i)
        if raw is not None:
            text, nxt = raw
            tokens.append(Token("STRING", text, line))
            line += advance_lines(i, nxt)
            i = nxt
            continue

        if ch == '"' or (ch in ("b", "c") and i + 1 < n and source[i + 1] == '"'):
            text, nxt = _scan_quoted_string(source, i)
            tokens.append(Token("STRING", text, line))
            line += advance_lines(i, nxt)
            i = nxt
            continue

        char_end = _try_skip_char_literal(source, i)
        if char_end is not None:
            line += advance_lines(i, char_end)
            i = char_end
            continue

        if source.startswith("::", i):
            tokens.append(Token("COLONCOLON", "::", line))
            i += 2
            continue

        if ch.isalpha() or ch == "_":
            j = i + 1
            while j < n and (source[j].isalnum() or source[j] == "_"):
                j += 1
            tokens.append(Token("IDENT", source[i:j], line))
            i = j
            continue

        if ch in ("(", ")", ",", "=", ";", "{", "}", ":"):
            tokens.append(Token("PUNCT", ch, line))
            i += 1
            continue

        i += 1

    return tokens


def _callee_before_lparen(tokens: list[Token], lparen_idx: int) -> tuple[str, ...] | None:
    """Return identifier path immediately preceding '(' at lparen_idx."""
    parts: list[str] = []
    idx = lparen_idx - 1
    while idx >= 0 and tokens[idx].kind == "IDENT":
        parts.append(tokens[idx].value)
        if idx >= 2 and tokens[idx - 1].kind == "COLONCOLON":
            idx -= 2
        else:
            break
    if not parts:
        return None
    parts.reverse()
    return tuple(parts)


def _is_bilingual_second_arg(tokens: list[Token], str_idx: int) -> bool:
    """Return True if tokens[str_idx] is the 2nd arg of tr/t/i18n::t/crate::i18n::t."""
    if str_idx < 4:
        return False
    if tokens[str_idx - 1] != Token("PUNCT", ",", tokens[str_idx - 1].line):
        return False
    arg1 = tokens[str_idx - 2]
    if arg1.kind != "STRING" or CJK_RE.search(arg1.value):
        return False
    lparen = tokens[str_idx - 3]
    if lparen.kind != "PUNCT" or lparen.value != "(":
        return False
    callee = _callee_before_lparen(tokens, str_idx - 3)
    return callee in BILINGUAL_CALLEES


def _is_skills_md_zh(tokens: list[Token], str_idx: int) -> bool:
    """Return True if tokens[str_idx] is assigned to SKILLS_MD_ZH."""
    if str_idx < 2:
        return False
    if tokens[str_idx - 1].kind != "PUNCT" or tokens[str_idx - 1].value != "=":
        return False
    idx = str_idx - 2
    while idx >= 0:
        tok = tokens[idx]
        if tok.kind == "PUNCT" and tok.value in (";", "{", "}"):
            return False
        if tok.kind == "IDENT" and tok.value == "SKILLS_MD_ZH":
            return True
        idx -= 1
    return False


def _is_allowed_for_file(rel_path: str, literal: str) -> bool:
    norm = rel_path.replace("\\", "/")
    if literal in ALLOWED_LITERALS_BY_FILE.get(norm, ()):
        return True
    if norm == "crates/shutong-client/src/mcp_tools.rs":
        stripped = literal.lstrip()
        if stripped.startswith("{"):
            try:
                obj = json.loads(literal)
            except json.JSONDecodeError:
                return False
            if isinstance(obj, dict) and "example" in obj:
                obj.pop("example", None)
                return not CJK_RE.search(json.dumps(obj, ensure_ascii=False))
    return False


def check_source(source: str, rel_path: str = "<memory>") -> list[tuple[int, str]]:
    """Return (line_number, literal_text) for each unexpected CJK literal."""
    tokens = tokenize_rust_prod(source)
    violations: list[tuple[int, str]] = []
    for idx, tok in enumerate(tokens):
        if tok.kind != "STRING":
            continue
        if not CJK_RE.search(tok.value):
            continue
        if _is_bilingual_second_arg(tokens, idx):
            continue
        if _is_skills_md_zh(tokens, idx):
            continue
        if _is_allowed_for_file(rel_path, tok.value):
            continue
        violations.append((tok.line, tok.value))
    return violations


def check_files(paths: list[Path], repo_root: Path) -> list[tuple[str, int, str]]:
    all_violations: list[tuple[str, int, str]] = []
    for path in paths:
        try:
            rel = path.resolve().relative_to(repo_root.resolve()).as_posix()
        except ValueError:
            rel = path.as_posix()
        source = path.read_text(encoding="utf-8")
        for line_no, literal in check_source(source, rel):
            all_violations.append((rel, line_no, literal))
    return all_violations


def main(argv: list[str] | None = None) -> int:
    args = sys.argv[1:] if argv is None else argv
    repo_root = Path(__file__).resolve().parent.parent
    paths = [Path(a) if Path(a).is_absolute() else repo_root / a for a in args] if args else [
        repo_root / rel for rel in DEFAULT_GUARDED_FILES
    ]
    missing = [p for p in paths if not p.is_file()]
    if missing:
        for p in missing:
            print(f"ERROR: guarded file not found: {p}", file=sys.stderr)
        return 1

    violations = check_files(paths, repo_root)
    if violations:
        for rel, line_no, literal in violations:
            snippet = literal.replace("\n", "\\n")
            if len(snippet) > 80:
                snippet = snippet[:77] + "..."
            print(
                f"ERROR: {rel}:{line_no}: unexpected CJK string literal: {snippet}",
                file=sys.stderr,
            )
        return 1

    print(f"Backend i18n check PASSED ({len(paths)} files scanned, 0 unexpected CJK literals).")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
