#!/usr/bin/env python3
"""Automated sandbox regression tests for scripts/deploy_kernel.sh.

Covers legacy /api/runtime build_id preservation (without version field),
strict rollback health validation, launchd bootout timeout protection,
running process executable path verification, OLD-arg mismatch handling,
and existing upgrade fail-closed guardrails.

Uses only synthetic data and mock launchctl; never touches production paths,
ports, services, or real databases.
"""

import json
import os
import re
import shutil
import subprocess
import tempfile
import unittest

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SCRIPT = os.path.join(REPO_ROOT, "scripts", "deploy_kernel.sh")


def _read_repo_version():
    cargo_toml = os.path.join(REPO_ROOT, "Cargo.toml")
    with open(cargo_toml, encoding="utf-8") as f:
        text = f.read()
    m = re.search(r'^version\s*=\s*"([^"]+)"', text, re.MULTILINE)
    if not m:
        raise RuntimeError(f"Unable to parse version from {cargo_toml}")
    return m.group(1)


NEW_VER = _read_repo_version()
_NEW_MAJOR = int(NEW_VER.split(".", 1)[0])
HIGHER_VER = f"{_NEW_MAJOR + 1}.0.0"

OLD_BID = "1" * 64
MF_BAD_BID = "2" * 64
NEW_BID = "3" * 64
WRONG_BID = "4" * 64

VALID_PLIST = """<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>com.shutong.sandbox.probe</string>
  <key>ProgramArguments</key><array><string>/usr/bin/true</string></array>
</dict></plist>
"""


def _write_exec(path, content):
    with open(path, "w", encoding="utf-8") as f:
        f.write(content)
    os.chmod(path, 0o755)


class SemverTests(unittest.TestCase):
    def check_version(self, current, target, expected, allow=False):
        # Run just the production comparator, without deployment preflight or I/O.
        with open(SCRIPT, encoding="utf-8") as script:
            source = script.read()
        start = source.index("check_upgrade_version() {")
        end = source.index("\n}", start) + 2
        command = source[start:end] + '\ncheck_upgrade_version "$@"'
        result = subprocess.run(["bash", "-c", command, "semver", current, target,
                                 "1" if allow else "0"], capture_output=True, text=True)
        self.assertEqual(result.returncode, expected, (current, target, result.stderr))

    def test_semver_prerelease_order(self):
        versions = ["1.0.0-alpha", "1.0.0-alpha.1", "1.0.0-alpha.beta",
                    "1.0.0-beta", "1.0.0-beta.2", "1.0.0-beta.11",
                    "1.0.0-rc.2", "1.0.0-rc.10", "1.0.0"]
        for low, high in zip(versions, versions[1:]):
            self.check_version(low, high, 0)
            self.check_version(high, low, 1)
        self.check_version("0.6.238-rc.10", "0.6.238-rc.2", 0, allow=True)

    def test_semver_metadata_and_invalid_versions(self):
        self.check_version("v1.0.0-rc.2+prod", "1.0.0-rc.2+dev-01", 0)
        for bad in ["1.0.0-rc.01", "01.0.0", "1.0.0+bad..tag", "1.0.0-"]:
            self.check_version(bad, "1.0.0", 2, allow=True)
            self.check_version("1.0.0", bad, 2)


class DeployKernelSandboxTests(unittest.TestCase):
    def setUp(self):
        self.sb = tempfile.mkdtemp(prefix="shutong-deploy-test-")
        self.src_new = os.path.join(self.sb, "src-new")
        self.src_trap = os.path.join(self.sb, "src-trap")
        self.bin_dir = os.path.join(self.sb, "bin")
        self.bk_dir = os.path.join(self.sb, "bk")
        self.plist = os.path.join(self.sb, "probe.plist")
        self.mock_lc = os.path.join(self.sb, "mock_launchctl")
        self.touched = os.path.join(self.sb, "TOUCHED_DB")
        self.src_touched = os.path.join(self.sb, "SRC_TOUCHED")
        for d in (self.src_new, self.src_trap, self.bin_dir, self.bk_dir):
            os.makedirs(d)
        with open(self.plist, "w", encoding="utf-8") as f:
            f.write(VALID_PLIST)
        self._set_mock_launchctl(print_rc=1, pid=None)
        self._reset_live_legacy_traps()
        for name in ("st-kernel", "st-cli", "st-mcp"):
            self._make_new_bin(
                os.path.join(self.src_new, name), NEW_VER, NEW_BID, f"NEW_{name}_237"
            )
            self._make_trap_bin(
                os.path.join(self.src_trap, name), f"TRAP_{name}_237", self.src_touched
            )

    def tearDown(self):
        shutil.rmtree(self.sb, ignore_errors=True)

    def _set_mock_launchctl(self, print_rc=1, pid=None, always_loaded=False):
        if always_loaded:
            body = """#!/bin/bash
if [[ "${1:-}" == "print" ]]; then
  echo "state = running"
  echo "pid = 999999"
  exit 0
fi
exit 0
"""
        elif pid is not None:
            body = f"""#!/bin/bash
if [[ "${{1:-}}" == "print" ]]; then
  if [[ "${{MOCK_BOOTOUT_DONE:-}}" == "1" ]] || [[ -f "{self.sb}/booted_out" ]]; then
    if [[ ! -f "{self.sb}/bootstrapped" ]]; then
      exit 1
    fi
  fi
  echo "state = running"
  echo "pid = {pid}"
  exit 0
fi
if [[ "${{1:-}}" == "bootout" ]]; then
  touch "{self.sb}/booted_out"
  rm -f "{self.sb}/bootstrapped"
  exit 0
fi
if [[ "${{1:-}}" == "bootstrap" ]]; then
  touch "{self.sb}/bootstrapped"
  exit 0
fi
exit 0
"""
        else:
            body = f"""#!/bin/bash
if [[ "${{1:-}}" == "print" ]]; then
  exit {print_rc}
fi
exit 0
"""
        _write_exec(self.mock_lc, body)

    def _make_trap_bin(self, path, marker, sentinel):
        _write_exec(
            path,
            f"""#!/bin/bash
echo "executed:$*" >> "{sentinel}"
echo "{marker}"
""",
        )

    def _make_new_bin(self, path, ver, bid, marker):
        _write_exec(
            path,
            f"""#!/bin/bash
if [[ "${{1:-}}" == "--version" ]]; then
  echo "{os.path.basename(path)} {ver} (build {bid})"
  exit 0
fi
echo "{marker}"
""",
        )

    def _reset_live_legacy_traps(self):
        mf = os.path.join(self.bin_dir, ".bundle-manifest.json")
        if os.path.exists(mf):
            os.unlink(mf)
        for name in ("st-kernel", "st-cli", "st-mcp"):
            self._make_trap_bin(
                os.path.join(self.bin_dir, name), f"OLD_{name}_OLD", self.touched
            )

    def _write_manifest(self, payload):
        with open(os.path.join(self.bin_dir, ".bundle-manifest.json"), "w", encoding="utf-8") as f:
            json.dump(payload, f)

    def _live_kernel_text(self):
        with open(os.path.join(self.bin_dir, "st-kernel"), encoding="utf-8", errors="replace") as f:
            return f.read()

    def _run(
        self,
        old_ver="0.6.236",
        src=None,
        args=(),
        env_extra=None,
        marks=("NEW_st-kernel_237", "NEW_st-cli_237", "NEW_st-mcp_237"),
        skip_proc=True,
    ):
        env = os.environ.copy()
        sandbox_root = os.path.dirname(self.bk_dir)
        env.update(
            {
                "ST_HOME": os.path.join(sandbox_root, "st_home"),
                "ST_DEPLOY_LOCK_DIR": os.path.join(sandbox_root, "upgrade_locks"),
                "ST_DEPLOY_SRC": src or self.src_new,
                "ST_DEPLOY_BIN": self.bin_dir,
                "ST_DEPLOY_BK": self.bk_dir,
                "ST_DEPLOY_PLIST": self.plist,
                "ST_DEPLOY_LAUNCHCTL": self.mock_lc,
                "ST_DEPLOY_LABEL": "gui/0/com.shutong.sandbox.probe",
                "ST_DEPLOY_SKIP_ARCH_CHECK": "1",
                "ST_DEPLOY_HEALTH": '{"initialized":true}',
            }
        )
        if skip_proc:
            env["ST_DEPLOY_SKIP_PROC_CHECK"] = "1"
        else:
            env.pop("ST_DEPLOY_SKIP_PROC_CHECK", None)
        if env_extra:
            env.update(env_extra)
        return subprocess.run(
            ["bash", SCRIPT, old_ver, *marks, *args],
            env=env,
            capture_output=True,
            text=True,
            errors="replace",
        )

    # 1. Legacy runtime without version, with valid 64-hex build_id (version from manifest)
    def test_01_legacy_runtime_no_version_preserves_build_id_over_manifest(self):
        self._write_manifest({"version": "0.6.236", "build_id": MF_BAD_BID})
        r = self._run(
            old_ver="0.6.200",
            env_extra={
                "ST_DEPLOY_CUR_RUNTIME": json.dumps(
                    {"api_version": 1, "build_id": OLD_BID, "ui": "react", "assets": "embedded"}
                )
            },
        )
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn(f"旧指纹={OLD_BID[:12]}[/api/runtime]", r.stdout)
        self.assertIn("现役 0.6.236 [来源：.bundle-manifest.json]", r.stdout)
        self.assertFalse(os.path.exists(self.touched))

    # 2. Legacy without manifest, with valid runtime build_id; corrupted manifest never overrides
    def test_02_no_manifest_or_corrupt_manifest_keeps_runtime_build_id(self):
        r = self._run(
            old_ver="0.6.236",
            env_extra={
                "ST_DEPLOY_CUR_RUNTIME": json.dumps(
                    {"api_version": 1, "build_id": OLD_BID, "ui": "react", "assets": "embedded"}
                )
            },
        )
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn(f"旧指纹={OLD_BID[:12]}[/api/runtime]", r.stdout)
        self.assertIn("现役 0.6.236 [来源：arg:<old>]", r.stdout)
        self.assertFalse(os.path.exists(self.touched))

        # Corrupt manifest must not overwrite runtime build_id
        with open(os.path.join(self.bin_dir, ".bundle-manifest.json"), "w", encoding="utf-8") as f:
            f.write("{corrupt-json")
        r2 = self._run(
            old_ver="0.6.236",
            env_extra={
                "ST_DEPLOY_CUR_RUNTIME": json.dumps(
                    {"api_version": 1, "build_id": OLD_BID, "ui": "react", "assets": "embedded"}
                )
            },
        )
        self.assertEqual(r2.returncode, 0, r2.stdout + r2.stderr)
        self.assertIn(f"旧指纹={OLD_BID[:12]}[/api/runtime]", r2.stdout)
        self.assertFalse(os.path.exists(self.touched))

    # 3. Missing version filled by OLD, runtime build_id preserved, legacy binary never executed
    def test_03_missing_version_filled_by_old_keeps_fingerprint_without_exec(self):
        r = self._run(
            old_ver="0.6.236",
            args=("--apply",),
            env_extra={
                "ST_DEPLOY_CUR_RUNTIME": json.dumps({"api_version": 1, "build_id": OLD_BID}),
                "ST_DEPLOY_RUNTIME": json.dumps({"api_version": 1, "version": NEW_VER, "build_id": WRONG_BID}),
                "ST_DEPLOY_ROLLBACK_RUNTIME": json.dumps({"api_version": 1, "build_id": OLD_BID}),
            },
        )
        self.assertNotEqual(r.returncode, 0, r.stdout)
        self.assertIn("ROLLBACK_OK", r.stdout)
        self.assertIn(f"build_id={OLD_BID[:12]}", r.stdout)
        with open(os.path.join(self.bin_dir, ".bundle-manifest.json"), encoding="utf-8") as f:
            mf = json.load(f)
        self.assertEqual(mf["version"], "0.6.236")
        self.assertEqual(mf["build_id"], OLD_BID)
        self.assertFalse(os.path.exists(self.touched))

    # 4. Rollback missing build_id fails
    def test_04_rollback_missing_build_id_rejected(self):
        r = self._run(
            args=("--apply",),
            env_extra={
                "ST_DEPLOY_CUR_RUNTIME": json.dumps({"api_version": 1, "version": "0.6.236", "build_id": OLD_BID}),
                "ST_DEPLOY_RUNTIME": json.dumps({"api_version": 1, "version": NEW_VER, "build_id": WRONG_BID}),
                "ST_DEPLOY_ROLLBACK_RUNTIME": json.dumps({"api_version": 1, "version": "0.6.236"}),
            },
        )
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("rollback_missing_build_id", r.stdout)
        self.assertNotIn("ROLLBACK_OK", r.stdout)

    # 5. Rollback mismatched build_id fails
    def test_05_rollback_build_id_mismatch_rejected(self):
        r = self._run(
            args=("--apply",),
            env_extra={
                "ST_DEPLOY_CUR_RUNTIME": json.dumps({"api_version": 1, "version": "0.6.236", "build_id": OLD_BID}),
                "ST_DEPLOY_RUNTIME": json.dumps({"api_version": 1, "version": NEW_VER, "build_id": WRONG_BID}),
                "ST_DEPLOY_ROLLBACK_RUNTIME": json.dumps(
                    {"api_version": 1, "version": "0.6.236", "build_id": WRONG_BID}
                ),
            },
        )
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("rollback_build_id_mismatch", r.stdout)
        self.assertNotIn("ROLLBACK_OK", r.stdout)

    # 6. Rollback invalid build_id types & formats fail
    def test_06_rollback_bad_build_id_type_and_format_rejected(self):
        bad_cases = [
            (123, "rollback_bad_build_id_type"),
            (True, "rollback_bad_build_id_type"),
            (["abc"], "rollback_bad_build_id_type"),
            (None, "rollback_missing_build_id"),
            ("", "rollback_bad_build_id_format"),
            ("A" * 64, "rollback_bad_build_id_format"),
            ("deadbeef", "rollback_bad_build_id_format"),
        ]
        for bad_bid, expected_code in bad_cases:
            with self.subTest(bad_bid=bad_bid):
                self._reset_live_legacy_traps()
                r = self._run(
                    args=("--apply",),
                    env_extra={
                        "ST_DEPLOY_CUR_RUNTIME": json.dumps(
                            {"api_version": 1, "version": "0.6.236", "build_id": OLD_BID}
                        ),
                        "ST_DEPLOY_RUNTIME": json.dumps(
                            {"api_version": 1, "version": NEW_VER, "build_id": WRONG_BID}
                        ),
                        "ST_DEPLOY_ROLLBACK_RUNTIME": json.dumps(
                            {"api_version": 1, "version": "0.6.236", "build_id": bad_bid}
                        ),
                    },
                )
                self.assertNotEqual(r.returncode, 0)
                self.assertIn(expected_code, r.stdout, r.stdout)
                self.assertNotIn("ROLLBACK_OK", r.stdout)

    # 7. Rollback version mismatch fails even when build_id matches
    def test_07_rollback_version_mismatch_rejected(self):
        r = self._run(
            args=("--apply",),
            env_extra={
                "ST_DEPLOY_CUR_RUNTIME": json.dumps({"api_version": 1, "version": "0.6.236", "build_id": OLD_BID}),
                "ST_DEPLOY_RUNTIME": json.dumps({"api_version": 1, "version": NEW_VER, "build_id": WRONG_BID}),
                "ST_DEPLOY_ROLLBACK_RUNTIME": json.dumps(
                    {"api_version": 1, "version": "0.6.235", "build_id": OLD_BID}
                ),
            },
        )
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("rollback_version_mismatch:0.6.235", r.stdout)
        self.assertNotIn("ROLLBACK_OK", r.stdout)

    # 8. Rollback legacy without version succeeds iff build_id matches PREV_BUILD_ID
    def test_08_rollback_legacy_without_version_allowed_when_build_id_matches(self):
        r = self._run(
            args=("--apply",),
            env_extra={
                "ST_DEPLOY_CUR_RUNTIME": json.dumps({"api_version": 1, "build_id": OLD_BID}),
                "ST_DEPLOY_RUNTIME": json.dumps({"api_version": 1, "version": NEW_VER, "build_id": WRONG_BID}),
                "ST_DEPLOY_ROLLBACK_RUNTIME": json.dumps({"api_version": 1, "build_id": OLD_BID}),
            },
        )
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("ROLLBACK_OK version=0.6.236", r.stdout)
        self.assertIn("OLD_st-kernel_OLD", self._live_kernel_text())

    # 9. Rollback with matching version and build_id succeeds
    def test_09_rollback_matching_version_and_build_id_succeeds(self):
        r = self._run(
            args=("--apply",),
            env_extra={
                "ST_DEPLOY_CUR_RUNTIME": json.dumps({"api_version": 1, "version": "0.6.236", "build_id": OLD_BID}),
                "ST_DEPLOY_RUNTIME": json.dumps({"api_version": 1, "version": NEW_VER, "build_id": WRONG_BID}),
                "ST_DEPLOY_ROLLBACK_RUNTIME": json.dumps(
                    {"api_version": 1, "version": "0.6.236", "build_id": OLD_BID}
                ),
            },
        )
        self.assertNotEqual(r.returncode, 0)
        self.assertIn(f"ROLLBACK_OK version=0.6.236 build_id={OLD_BID[:12]}", r.stdout)
        self.assertIn("OLD_st-kernel_OLD", self._live_kernel_text())

    # 10. Rollback launchd bootout timeout aborts before replacing files and keeps backup
    def test_10_rollback_bootout_timeout_refuses_swap_and_keeps_backup(self):
        # First allow upgrade bootout to succeed, then force rollback bootout to hang.
        lc_toggle = os.path.join(self.sb, "lc_toggle")
        state_file = os.path.join(self.sb, "bootout_count")
        _write_exec(
            lc_toggle,
            f"""#!/bin/bash
if [[ "${{1:-}}" == "bootout" ]]; then
  n=$(cat "{state_file}" 2>/dev/null || echo 0)
  echo $((n+1)) > "{state_file}"
  exit 0
fi
if [[ "${{1:-}}" == "print" ]]; then
  n=$(cat "{state_file}" 2>/dev/null || echo 0)
  if [[ "$n" -ge 2 ]]; then
    echo "state = running"
    echo "pid = 12345"
    exit 0
  fi
  exit 1
fi
exit 0
""",
        )
        r = self._run(
            args=("--apply",),
            env_extra={
                "ST_DEPLOY_LAUNCHCTL": lc_toggle,
                "ST_DEPLOY_ROLLBACK_BOOTOUT_TIMEOUT": "1",
                "ST_DEPLOY_CUR_RUNTIME": json.dumps({"api_version": 1, "version": "0.6.236", "build_id": OLD_BID}),
                "ST_DEPLOY_RUNTIME": json.dumps({"api_version": 1, "version": NEW_VER, "build_id": WRONG_BID}),
                "ST_DEPLOY_ROLLBACK_RUNTIME": json.dumps(
                    {"api_version": 1, "version": "0.6.236", "build_id": OLD_BID}
                ),
            },
        )
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("回滚卸载超时", r.stdout)
        self.assertIn("禁止继续替换程序文件", r.stdout)
        self.assertNotIn("ROLLBACK_OK", r.stdout)
        # Live file remains the newly installed binary (rollback did not overwrite running service)
        self.assertIn("NEW_st-kernel_237", self._live_kernel_text())
        self.assertTrue(any(x.startswith("backup-bin-0.6.236-") for x in os.listdir(self.bk_dir)))

    # 11. Rollback running process executable path check (wrong path rejected, right path accepted)
    def test_11_rollback_process_path_verification(self):
        if shutil.which("cc") is None:
            self.skipTest("cc compiler not available to build synthetic helper binary")
        helper_src = b"#include <unistd.h>\nint main(void){sleep(60);return 0;}\n"
        wrong_exe = os.path.join(self.sb, "wrong-kernel")
        subprocess.run(["cc", "-x", "c", "-", "-o", wrong_exe], input=helper_src, check=True)
        wrong_proc = subprocess.Popen([wrong_exe])
        try:
            self._set_mock_launchctl(pid=wrong_proc.pid)
            r_bad = self._run(
                args=("--apply",),
                skip_proc=False,
                env_extra={
                    "ST_DEPLOY_CUR_RUNTIME": json.dumps({"api_version": 1, "version": "0.6.236", "build_id": OLD_BID}),
                    "ST_DEPLOY_RUNTIME": json.dumps({"api_version": 1, "version": NEW_VER, "build_id": WRONG_BID}),
                    "ST_DEPLOY_ROLLBACK_RUNTIME": json.dumps(
                        {"api_version": 1, "version": "0.6.236", "build_id": OLD_BID}
                    ),
                },
            )
            self.assertNotEqual(r_bad.returncode, 0)
            self.assertIn("运行进程可执行文件路径不匹配", r_bad.stdout)
            self.assertIn("wrong-kernel", r_bad.stdout)
            self.assertNotIn("<defunct>", r_bad.stdout)
            self.assertNotIn("ROLLBACK_OK", r_bad.stdout)
        finally:
            wrong_proc.terminate()
            wrong_proc.wait(timeout=5)

        # Positive control: process launched from actual $BIN/st-kernel path passes
        self._reset_live_legacy_traps()
        for f in ("booted_out", "bootstrapped"):
            p = os.path.join(self.sb, f)
            if os.path.exists(p):
                os.unlink(p)
        right_exe = os.path.join(self.bin_dir, "st-kernel")
        subprocess.run(["cc", "-x", "c", "-", "-o", right_exe], input=helper_src, check=True)
        right_proc = subprocess.Popen([right_exe])
        try:
            self._set_mock_launchctl(pid=right_proc.pid)
            r_ok = self._run(
                args=("--apply",),
                skip_proc=False,
                env_extra={
                    "ST_DEPLOY_CUR_RUNTIME": json.dumps({"api_version": 1, "version": "0.6.236", "build_id": OLD_BID}),
                    "ST_DEPLOY_RUNTIME": json.dumps({"api_version": 1, "version": NEW_VER, "build_id": WRONG_BID}),
                    "ST_DEPLOY_ROLLBACK_RUNTIME": json.dumps(
                        {"api_version": 1, "version": "0.6.236", "build_id": OLD_BID}
                    ),
                },
            )
            self.assertNotEqual(r_ok.returncode, 0)
            self.assertIn(f"ROLLBACK_OK version=0.6.236 build_id={OLD_BID[:12]}", r_ok.stdout)
        finally:
            right_proc.terminate()
            right_proc.wait(timeout=5)

    # 12. OLD arg disagrees with detected CUR_VER -> rollback manifest & check use CUR_VER
    def test_12_old_arg_mismatch_uses_detected_cur_ver_for_rollback(self):
        self._write_manifest({"version": "0.6.236", "build_id": OLD_BID})
        r = self._run(
            old_ver="0.6.200",
            args=("--apply",),
            env_extra={
                "ST_DEPLOY_CUR_RUNTIME": json.dumps({"api_version": 1, "build_id": OLD_BID}),
                "ST_DEPLOY_RUNTIME": json.dumps({"api_version": 1, "version": NEW_VER, "build_id": WRONG_BID}),
                "ST_DEPLOY_ROLLBACK_RUNTIME": json.dumps(
                    {"api_version": 1, "version": "0.6.236", "build_id": OLD_BID}
                ),
            },
        )
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("参数 OLD='0.6.200' 与实际探测版本 '0.6.236'", r.stdout)
        self.assertIn("ROLLBACK_OK version=0.6.236", r.stdout)
        with open(os.path.join(self.bin_dir, ".bundle-manifest.json"), encoding="utf-8") as f:
            mf = json.load(f)
        self.assertEqual(mf["version"], "0.6.236")
        self.assertEqual(mf["build_id"], OLD_BID)

    # 13. Unknown PREV_BUILD_ID -> rollback explicitly marked unverified, never ROLLBACK_OK
    def test_13_rollback_without_prev_build_id_is_unverified(self):
        r = self._run(
            old_ver="0.6.236",
            args=("--apply",),
            env_extra={
                "ST_DEPLOY_RUNTIME": json.dumps({"api_version": 1, "version": NEW_VER, "build_id": WRONG_BID}),
                "ST_DEPLOY_ROLLBACK_RUNTIME": json.dumps({"api_version": 1, "version": "0.6.236"}),
            },
        )
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("rollback_unverified_identity", r.stdout)
        self.assertIn("回滚未验证", r.stdout)
        self.assertNotIn("ROLLBACK_OK", r.stdout)

    # 14. Existing upgrade safety guardrails remain intact
    def test_14_existing_upgrade_guardrails_intact(self):
        # Unparseable version fails closed without executing legacy binary
        r_bad = self._run(old_ver="unknown")
        self.assertNotEqual(r_bad.returncode, 0)
        self.assertIn("拒绝执行历史二进制", r_bad.stdout)
        self.assertFalse(os.path.exists(self.touched))

        # Downgrade refused
        r_down = self._run(
            old_ver="0.6.236",
            env_extra={
                "ST_DEPLOY_CUR_RUNTIME": json.dumps(
                    {"api_version": 1, "version": HIGHER_VER, "build_id": OLD_BID}
                )
            },
        )
        self.assertNotEqual(r_down.returncode, 0)
        self.assertIn("拒绝降级部署", r_down.stdout)

        # Invalid source binary rejected in isolated probe
        r_trap = self._run(
            src=self.src_trap,
            marks=("TRAP_st-kernel_237", "TRAP_st-cli_237", "TRAP_st-mcp_237"),
        )
        self.assertNotEqual(r_trap.returncode, 0)
        self.assertIn("无法从构建产物", r_trap.stdout)
        self.assertIn("OLD_st-kernel_OLD", self._live_kernel_text())

        # Full healthy upgrade succeeds and records version + build_id
        r_ok = self._run(
            old_ver="0.6.236",
            args=("--apply",),
            env_extra={
                "ST_DEPLOY_CUR_RUNTIME": json.dumps(
                    {"api_version": 1, "version": "0.6.236", "build_id": OLD_BID}
                ),
                "ST_DEPLOY_RUNTIME": json.dumps(
                    {"api_version": 1, "version": NEW_VER, "build_id": NEW_BID}
                ),
            },
        )
        self.assertEqual(r_ok.returncode, 0, r_ok.stdout + r_ok.stderr)
        self.assertIn("KERNEL_DEPLOY_OK", r_ok.stdout)
        with open(os.path.join(self.bin_dir, ".bundle-manifest.json"), encoding="utf-8") as f:
            mf = json.load(f)
        self.assertEqual(mf["version"], NEW_VER)
        self.assertEqual(mf["build_id"], NEW_BID)
        self.assertFalse(os.path.exists(self.touched))

    # 15. Active .upgrade.lock blocks concurrent --apply; lock is removed on exit
    def test_15_upgrade_lock_blocks_and_cleans_up(self):
        lock_dir = os.path.join(self.sb, "upgrade-locks")
        os.makedirs(lock_dir, exist_ok=True)
        lock_file = os.path.join(lock_dir, ".upgrade.lock")
        now_ep = int(__import__("time").time())
        with open(lock_file, "w", encoding="utf-8") as f:
            json.dump(
                {
                    "pid": os.getpid(),
                    "owner": "concurrent-test",
                    "operation": "apply",
                    "restore_point_id": "rp-1",
                    "started_at": now_ep,
                    "expires_at": now_ep + 300,
                },
                f,
            )
        r_blocked = self._run(
            old_ver="0.6.236",
            args=("--apply",),
            env_extra={"ST_DEPLOY_LOCK_DIR": lock_dir},
        )
        self.assertNotEqual(r_blocked.returncode, 0)
        self.assertIn(".upgrade.lock is held by active pid=", r_blocked.stdout)
        self.assertTrue(os.path.exists(lock_file))
        os.remove(lock_file)

        r_ok = self._run(
            old_ver="0.6.236",
            args=("--apply",),
            env_extra={
                "ST_DEPLOY_LOCK_DIR": lock_dir,
                "ST_DEPLOY_CUR_RUNTIME": json.dumps(
                    {"api_version": 1, "version": "0.6.236", "build_id": OLD_BID}
                ),
                "ST_DEPLOY_RUNTIME": json.dumps(
                    {"api_version": 1, "version": NEW_VER, "build_id": NEW_BID}
                ),
            },
        )
        self.assertEqual(r_ok.returncode, 0, r_ok.stdout + r_ok.stderr)
        self.assertFalse(os.path.exists(lock_file))


if __name__ == "__main__":
    unittest.main()
