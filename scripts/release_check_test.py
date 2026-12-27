#!/usr/bin/env python3
"""Unit tests for helper gates in scripts/release_check.sh."""

from __future__ import annotations

import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "scripts/release_check.sh"


def _run_helper(body: str, env_overrides: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
    env = os.environ.copy()
    if env_overrides:
        env.update(env_overrides)
    cmd = f'ST_RELEASE_CHECK_SOURCE_ONLY=1 source "{SCRIPT}" && {body}'
    return subprocess.run(
        ["bash", "-c", cmd],
        cwd=str(ROOT),
        env=env,
        capture_output=True,
        text=True,
    )


class ReleaseCheckTest(unittest.TestCase):
    def test_should_run_eval_gates(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            (repo / "docs/evals").mkdir(parents=True)

            r_absent = _run_helper(f'should_run_eval_gates "{repo}"', {"ST_REQUIRE_EVAL": "0"})
            self.assertNotEqual(r_absent.returncode, 0)

            lock = repo / "docs/evals/MODEL.lock"
            lock.write_text("", encoding="utf-8")
            r_empty = _run_helper(f'should_run_eval_gates "{repo}"', {"ST_REQUIRE_EVAL": "0"})
            self.assertNotEqual(r_empty.returncode, 0)

            lock.write_text("0123456789abcdef\n", encoding="utf-8")
            r_present = _run_helper(f'should_run_eval_gates "{repo}"', {"ST_REQUIRE_EVAL": "0"})
            self.assertEqual(r_present.returncode, 0)

            lock.unlink()
            r_forced = _run_helper(f'should_run_eval_gates "{repo}"', {"ST_REQUIRE_EVAL": "1"})
            self.assertEqual(r_forced.returncode, 0)

    def test_eval_model_lock_gate(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            log = Path(td) / "eval.log"
            log.write_text("模型指纹一致 0123456789abcdef\n", encoding="utf-8")
            r_ok = _run_helper(f'eval_model_lock_gate "{log}"')
            self.assertEqual(r_ok.returncode, 0)

            log.write_text("⚠️ unlocked-model（模型缺失）\n", encoding="utf-8")
            r_block = _run_helper(f'eval_model_lock_gate "{log}"', {"ST_EVAL_MODEL_SOFT": "0"})
            self.assertEqual(r_block.returncode, 2)

            r_soft = _run_helper(f'eval_model_lock_gate "{log}"', {"ST_EVAL_MODEL_SOFT": "1"})
            self.assertEqual(r_soft.returncode, 1)

    def test_eval_trend_gate(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            trend = Path(td) / "trend.jsonl"
            r_missing = _run_helper(
                "eval_trend_gate", {"ST_EVAL_TREND_FILE": str(trend), "ST_EVAL_TREND_SOFT": "0"}
            )
            self.assertEqual(r_missing.returncode, 0)
            self.assertIn("SKIP", r_missing.stdout)

            row1 = {"ts": "2026-12-20T00:00:00Z", "source": "release_check", "strict": True, "rank_metrics": {"hybrid": {"mrr": 0.90}}}
            row2_ok = {"ts": "2026-12-21T00:00:00Z", "source": "release_check", "strict": True, "rank_metrics": {"hybrid": {"mrr": 0.855}}}
            trend.write_text(json.dumps(row1) + "\n" + json.dumps(row2_ok) + "\n", encoding="utf-8")
            r_boundary = _run_helper(
                "eval_trend_gate", {"ST_EVAL_TREND_FILE": str(trend), "ST_EVAL_TREND_SOFT": "0"}
            )
            self.assertEqual(r_boundary.returncode, 0)

            row2_bad = {"ts": "2026-12-21T00:00:00Z", "source": "release_check", "strict": True, "rank_metrics": {"hybrid": {"mrr": 0.80}}}
            trend.write_text(json.dumps(row1) + "\n" + json.dumps(row2_bad) + "\n", encoding="utf-8")
            r_fail = _run_helper(
                "eval_trend_gate", {"ST_EVAL_TREND_FILE": str(trend), "ST_EVAL_TREND_SOFT": "0"}
            )
            self.assertEqual(r_fail.returncode, 2)

            r_soft = _run_helper(
                "eval_trend_gate", {"ST_EVAL_TREND_FILE": str(trend), "ST_EVAL_TREND_SOFT": "1"}
            )
            self.assertEqual(r_soft.returncode, 1)

    def test_scan_binaries_for_leaks(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            d = Path(td)
            clean = d / "clean.bin"
            clean.write_bytes(b"normal text sk-image-y-to-color hello world\x00")
            r_clean = _run_helper(f'scan_binaries_for_leaks "alice" "{clean}"')
            self.assertEqual(r_clean.stdout.strip(), "0")

            r_empty_user = _run_helper(f'scan_binaries_for_leaks "" "{clean}"')
            self.assertEqual(r_empty_user.stdout.strip(), "0")

            tok_sk = "sk-" + "test1234567890abcdef"
            tok_ghp = "ghp_" + "a" * 24
            tok_akia = "AKIA" + "1234567890ABCDEF"
            dirty = d / "dirty.bin"
            dirty.write_bytes(f"{tok_sk}\n{tok_ghp}\n{tok_akia}\nalice\n".encode("utf-8"))
            r_dirty = _run_helper(f'scan_binaries_for_leaks "alice" "{dirty}"')
            self.assertEqual(r_dirty.stdout.strip(), "4")

    def test_resolve_release_remote_ref_and_remap_and_progress(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            subprocess.run(["git", "init", str(repo)], check=True, capture_output=True)
            subprocess.run(["git", "-C", str(repo), "remote", "add", "origin", "https://example.com/a.git"], check=True)
            r_origin = _run_helper(f'resolve_release_remote_ref "{repo}"', {"ST_RELEASE_REMOTE": ""})
            self.assertEqual(r_origin.stdout.strip(), "origin/main")

            subprocess.run(["git", "-C", str(repo), "remote", "add", "github", "https://example.com/b.git"], check=True)
            r_gh = _run_helper(f'resolve_release_remote_ref "{repo}"', {"ST_RELEASE_REMOTE": ""})
            self.assertEqual(r_gh.stdout.strip(), "github/main")

            r_ovr = _run_helper(f'resolve_release_remote_ref "{repo}"', {"ST_RELEASE_REMOTE": "upstream"})
            self.assertEqual(r_ovr.stdout.strip(), "upstream/main")

        r_remap = _run_helper(
            'RUSTFLAGS="" CFLAGS="" CXXFLAGS=""; ensure_path_remap_flags; ensure_path_remap_flags; echo "$RUSTFLAGS|$CFLAGS|$CXXFLAGS"',
            {"HOME": "/Users/alice"},
        )
        self.assertEqual(
            r_remap.stdout.strip(),
            "--remap-path-prefix=/Users/alice=/buildhome|-ffile-prefix-map=/Users/alice=/buildhome|-ffile-prefix-map=/Users/alice=/buildhome",
        )

        r_prog = _run_helper("EVAL_SKIPPED=1 FROZEN_SKIPPED=1 render_progress 9")
        out = r_prog.stdout.strip()
        self.assertIn("SKIP 3eval严格跑", out)
        self.assertIn("SKIP 4lenient留痕", out)
        self.assertIn("SKIP 5冻结门", out)
        self.assertIn("SKIP 8eval趋势门", out)


if __name__ == "__main__":
    unittest.main()
