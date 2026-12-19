#!/usr/bin/env python3
"""Verify shutong-cli and shutong-mcp dependency graphs stay lightweight.

Uses `cargo metadata --locked --format-version 1` and inspects exact resolved
package names across normal + build dependencies (dev-dependencies excluded).
"""

from __future__ import annotations

import json
import subprocess
import sys

FORBIDDEN_COMMON = {
    "shutong-kernel",
    "shutong-desktop-spike",
    "app",
    "tauri",
    "tauri-build",
    "llama-cpp-2",
    "llama-cpp-sys-2",
    "candle-core",
    "candle-nn",
    "candle-transformers",
    "tokenizers",
    "parquet",
    "arrow-array",
    "arrow-schema",
    "axum",
    "jieba-rs",
}

FORBIDDEN_MCP_EXTRA = {
    "rusqlite",
    "libsqlite3-sys",
}


def load_metadata() -> dict:
    out = subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version", "1"],
        text=True,
    )
    return json.loads(out)


def collect_deps(meta: dict, root_name: str) -> set[str]:
    pkgs = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    root_id = next(p["id"] for p in meta["packages"] if p["name"] == root_name)

    visited: set[str] = set()
    stack = [root_id]
    while stack:
        cur = stack.pop()
        if cur in visited:
            continue
        visited.add(cur)
        node = nodes[cur]
        for dep in node["deps"]:
            kinds = {dk["kind"] for dk in dep.get("dep_kinds", [])}
            # Include normal (None) and build ("build") dependencies; skip dev-only.
            if not kinds or None in kinds or "build" in kinds:
                stack.append(dep["pkg"])
    return {pkgs[i]["name"] for i in visited if i != root_id}


def check_no_ui_build_script(meta: dict, root_name: str, deps: set[str]) -> list[str]:
    bad: list[str] = []
    for p in meta["packages"]:
        if p["name"] not in deps:
            continue
        for t in p.get("targets", []):
            if "custom-build" in t.get("kind", []):
                src = t.get("src_path", "")
                if src.endswith("/apps/kernel/build.rs") or src.endswith("\\apps\\kernel\\build.rs"):
                    bad.append(f"{root_name}: depends on kernel UI build script {src}")
    return bad


def main() -> int:
    meta = load_metadata()
    errors: list[str] = []
    for pkg, forbidden in [
        ("shutong-mcp", FORBIDDEN_COMMON | FORBIDDEN_MCP_EXTRA),
        ("shutong-cli", FORBIDDEN_COMMON),
    ]:
        deps = collect_deps(meta, pkg)
        hits = sorted(deps & forbidden)
        if hits:
            errors.append(f"{pkg}: forbidden normal/build deps found: {hits}")
        errors.extend(check_no_ui_build_script(meta, pkg, deps))
        print(f"OK {pkg}: {len(deps)} transitive normal/build packages checked")
    if errors:
        for e in errors:
            print(f"ERROR: {e}", file=sys.stderr)
        return 1
    print("Lightweight dependency check PASSED.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
