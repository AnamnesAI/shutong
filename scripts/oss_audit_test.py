"""Local, synthetic regression cases for source and history audits."""
import hashlib
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


class AuditTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)

    def scan(self, extra_env=None):
        script = Path(__file__).with_name("oss_audit.sh")
        env = dict(os.environ, OSS_AUDIT_EXTRA_PATTERNS_FILE=str(self.root / "absent"))
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            ["bash", str(script), "--tree", str(self.root)],
            env=env,
            capture_output=True, text=True, check=False,
        )

    def history(self, *emails, branch="main", msg="feat: clean synthetic commit", extra_env=None):
        # Simulate Git output without creating any commits or using local identities.
        stub = self.root / "git"
        stub.write_text(
            "#!/bin/bash\n"
            'case "$3" in\n'
            '  branch) echo "$TEST_BRANCH" ;;\n'
            '  log)\n'
            '    if [[ "$5" == *"%H%x00%B"* ]]; then\n'
            '      printf "0123456789abcdef0123456789abcdef01234567\\0%s\\0" "$TEST_MSG"\n'
            '    else\n'
            '      for email in $TEST_EMAILS; do printf "Example\\0%s\\0" "$email"; done\n'
            '    fi ;;\n'
            '  *) exit 2 ;;\n'
            'esac\n'
        )
        stub.chmod(0o700)
        env = dict(
            os.environ,
            HOME=str(self.root),
            PATH=str(self.root) + os.pathsep + os.environ["PATH"],
            OSS_AUDIT_EXTRA_PATTERNS_FILE=str(self.root / "absent"),
            TEST_BRANCH=branch,
            TEST_EMAILS=" ".join(emails),
            TEST_MSG=msg,
        )
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            ["bash", str(Path(__file__).with_name("oss_audit.sh")), "--history"],
            env=env,
            capture_output=True, text=True, check=False,
        )

    def test_history_noreply_and_branch(self):
        public = "alice@users.noreply.github.com"
        self.assertEqual(self.history(public, public).returncode, 0)
        self.assertEqual(
            self.history(public, "noreply@github.com", extra_env={"OSS_AUDIT_STRICT_IDENTITIES": "1"}).returncode,
            0,
        )
        self.assertNotEqual(self.history(public, public, branch="other").returncode, 0)
        self.assertNotEqual(self.history().returncode, 0)

    def test_history_allows_external_contributor_emails_by_default(self):
        contributor = "contributor@" + "gmail.com"
        other = "bob@example.com"
        self.assertEqual(self.history(contributor, other).returncode, 0)
        self.assertNotEqual(self.history("not-an-email", other).returncode, 0)
        # Local blocklist still blocks matching author/committer emails without echoing them.
        extra_tmp = tempfile.TemporaryDirectory()
        self.addCleanup(extra_tmp.cleanup)
        extra_file = Path(extra_tmp.name) / "extra.regex"
        blocked_email = "blocked-local@example.invalid"
        extra_file.write_text(blocked_email + "\n")
        res = self.history(
            blocked_email,
            other,
            extra_env={"OSS_AUDIT_EXTRA_PATTERNS_FILE": str(extra_file)},
        )
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("blocked author or committer", res.stderr)
        self.assertNotIn(blocked_email, res.stdout + res.stderr)

        # Explicitly approved identity digest exempts extra_re false positives on commit metadata.
        allowlist = self.root / ".config/shutong/oss_audit_identities"
        allowlist.parent.mkdir(parents=True, exist_ok=True)
        wrong = hashlib.sha256(f"Other <{blocked_email}>".encode()).hexdigest()
        allowlist.write_text(wrong + "\n")
        self.assertNotEqual(
            self.history(
                blocked_email,
                other,
                extra_env={"OSS_AUDIT_EXTRA_PATTERNS_FILE": str(extra_file)},
            ).returncode,
            0,
        )
        approved = hashlib.sha256(f"Example <{blocked_email}>".encode()).hexdigest()
        allowlist.write_text(approved + "\n")
        self.assertEqual(
            self.history(
                blocked_email,
                other,
                extra_env={"OSS_AUDIT_EXTRA_PATTERNS_FILE": str(extra_file)},
            ).returncode,
            0,
        )

    def test_history_strict_identities_rejects_unapproved_author_or_committer(self):
        public = "alice@users.noreply.github.com"
        other = "bob@example.com"
        strict = {"OSS_AUDIT_STRICT_IDENTITIES": "1"}
        for pair in [(other, public), (public, other)]:
            result = self.history(public, public, *pair, extra_env=strict)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("unapproved", result.stderr)
            self.assertNotIn(other, result.stdout + result.stderr)

    def test_local_identity_requires_exact_name_and_email(self):
        email = "bob@example.com"
        strict = {"OSS_AUDIT_STRICT_IDENTITIES": "1"}
        allowlist = self.root / ".config/shutong/oss_audit_identities"
        allowlist.parent.mkdir(parents=True)
        self.assertNotEqual(self.history(email, email, extra_env=strict).returncode, 0)
        wrong = hashlib.sha256(f"Other <{email}>".encode()).hexdigest()
        allowlist.write_text(wrong + "\n")
        self.assertNotEqual(self.history(email, email, extra_env=strict).returncode, 0)
        approved = hashlib.sha256(f"Example <{email}>".encode()).hexdigest()
        allowlist.write_text(f"# local identities\n{wrong}\n{approved}\n")
        self.assertEqual(self.history(email, email, extra_env=strict).returncode, 0)
        self.assertNotEqual(self.history(email, "alice@example.com", extra_env=strict).returncode, 0)

    def test_malformed_allowlist_fails_without_echo(self):
        allowlist = self.root / ".config/shutong/oss_audit_identities"
        allowlist.parent.mkdir(parents=True)
        allowlist.write_text("invalid-entry")
        public = "alice@users.noreply.github.com"
        for env in (None, {"OSS_AUDIT_STRICT_IDENTITIES": "1"}):
            result = self.history(public, public, extra_env=env)
            self.assertNotEqual(result.returncode, 0)
            self.assertNotIn("invalid-entry", result.stdout + result.stderr)

    def test_history_scans_commit_messages_without_echo(self):
        public = "alice@users.noreply.github.com"
        for label, bad_msg in [
            ("private_ip", "fix: bind to 10." + "20.30.40"),
            ("personal_email", "chore: author fixture@" + "gmail.com"),
            ("user_home_path", "fix: read /Users/" + "fixture_account/cfg"),
            ("cgnat_ip", "chore: peer 100." + "64.1.2"),
        ]:
            with self.subTest(label=label):
                result = self.history(public, public, msg=bad_msg)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"[{label}]", result.stderr)
                self.assertNotIn(bad_msg.split()[-1], result.stdout + result.stderr)

    def test_history_allows_contributor_trailer_emails_but_checks_extra_and_source(self):
        public = "alice@users.noreply.github.com"
        contrib = "contrib@" + "gmail.com"
        for trailer in (
            f"feat: change\n\nCo-authored-by: Contrib <{contrib}>",
            f"feat: change\n\nSigned-off-by: Contrib <{contrib}>",
        ):
            with self.subTest(trailer=trailer.splitlines()[-1].split(":")[0]):
                self.assertEqual(self.history(public, public, msg=trailer).returncode, 0)

        # Extra ruleset still blocks matching trailer emails without echo unless allowlisted.
        extra_tmp = tempfile.TemporaryDirectory()
        self.addCleanup(extra_tmp.cleanup)
        extra_file = Path(extra_tmp.name) / "extra.regex"
        blocked = "blocked-trailer@example.invalid"
        extra_file.write_text(blocked + "\n")
        res = self.history(
            public,
            public,
            msg=f"feat: change\n\nCo-authored-by: Someone <{blocked}>",
            extra_env={"OSS_AUDIT_EXTRA_PATTERNS_FILE": str(extra_file)},
        )
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("[extra]", res.stderr)
        self.assertNotIn(blocked, res.stdout + res.stderr)

        allowlist = self.root / ".config/shutong/oss_audit_identities"
        allowlist.parent.mkdir(parents=True, exist_ok=True)
        allowlist.write_text(hashlib.sha256(f"Someone <{blocked}>".encode()).hexdigest() + "\n")
        self.assertEqual(
            self.history(
                public,
                public,
                msg=f"feat: change\n\nCo-authored-by: Someone <{blocked}>",
                extra_env={"OSS_AUDIT_EXTRA_PATTERNS_FILE": str(extra_file)},
            ).returncode,
            0,
        )

        # Source tree scan still blocks both personal_email and extra_re without echo.
        (self.root / "sample").write_text(f"contact: {contrib}\n")
        src_res = self.scan()
        self.assertNotEqual(src_res.returncode, 0)
        self.assertIn("sample:1: [personal_email]", src_res.stderr)
        self.assertNotIn(contrib, src_res.stdout + src_res.stderr)
        (self.root / "sample").write_text(f"contact: {blocked}\n")
        src_extra = self.scan(extra_env={"OSS_AUDIT_EXTRA_PATTERNS_FILE": str(extra_file)})
        self.assertNotEqual(src_extra.returncode, 0)
        self.assertIn("sample:1: [extra]", src_extra.stderr)
        self.assertNotIn(blocked, src_extra.stdout + src_extra.stderr)

    def test_generic_examples(self):
        (self.root / "sample").write_text(
            "http://127.0.0.1:8431 example.com 198.51.100.1 /Users/alice "
            "postgres://[REDACTED:db_conn]@db.example.com:5432/app "
            "Authorization: Bearer <token> "
            "https://example-demo.trycloudflare.com https://xxx.trycloudflare.com"
        )
        self.assertEqual(self.scan().returncode, 0)

    def test_report_never_echoes_matches(self):
        for label, value in (
            ("github_pat", "ghp_" + "x" * 22),
            ("private_ip", "10." + "1.2.3"),
            ("cgnat_ip", "100." + "100.2.3"),
            ("user_home_path", "/Users/" + "fixture_account"),
            ("windows_home", "C:" + "\\Users\\" + "fixture_account"),
            ("private_key", "-----BEGIN " + "PRIVATE KEY-----"),
            ("webhook_url", "https://bot.example.com/open-apis/bot/v2/hook/" + "1234567890abcdef"),
            ("jwt_token", "eyJhbGciOiJIUzI1NiJ9." + "eyJzdWIiOiIxMjM0NTY3ODkwIn0." + "SflKxwRJSMeKKF2QT4fwpMeJf36POk6y"),
            ("conn_str_secret", "postgres://alice:" + "synthpw123" + "@db.example.com/app"),
            ("cloud_key", "AIza" + "SyA1234567890abcdefghijklmnopqrstuv"),
        ):
            with self.subTest(kind=label):
                (self.root / "sample").write_text("example\n" + value)
                result = self.scan()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"sample:2: [{label}]", result.stderr)
                self.assertNotIn(value, result.stderr + result.stdout)

    def test_require_extra_and_invalid_extra_regex(self):
        (self.root / "sample").write_text("clean content\n")
        # Missing extra file fails when OSS_AUDIT_REQUIRE_EXTRA=1.
        missing = self.scan(extra_env={"OSS_AUDIT_REQUIRE_EXTRA": "1"})
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn("OSS_AUDIT_REQUIRE_EXTRA", missing.stderr)

        # Empty / comment-only extra file also fails when required.
        # Keep extra ruleset outside the scanned tree so the rule file doesn't self-match.
        extra_tmp = tempfile.TemporaryDirectory()
        self.addCleanup(extra_tmp.cleanup)
        extra_file = Path(extra_tmp.name) / "extra.regex"
        extra_file.write_text("# comment only\n\n")
        empty = self.scan(extra_env={
            "OSS_AUDIT_REQUIRE_EXTRA": "1",
            "OSS_AUDIT_EXTRA_PATTERNS_FILE": str(extra_file),
        })
        self.assertNotEqual(empty.returncode, 0)

        # Invalid regex fails without echoing raw pattern.
        bad_pat = "forbidden_[unclosed"
        extra_file.write_text(bad_pat + "\n")
        bad = self.scan(extra_env={"OSS_AUDIT_EXTRA_PATTERNS_FILE": str(extra_file)})
        self.assertNotEqual(bad.returncode, 0)
        self.assertIn("invalid regex", bad.stderr)
        self.assertNotIn(bad_pat, bad.stdout + bad.stderr)

        # Valid extra ruleset passes clean files and flags matches without echoing term.
        term = "INTERNAL_SYNTH_TOKEN_XYZ"
        extra_file.write_text(term + "\n")
        ok = self.scan(extra_env={
            "OSS_AUDIT_REQUIRE_EXTRA": "1",
            "OSS_AUDIT_EXTRA_PATTERNS_FILE": str(extra_file),
        })
        self.assertEqual(ok.returncode, 0)
        self.assertIn("private ruleset loaded", ok.stdout)

        (self.root / "sample").write_text("hit " + term + "\n")
        flagged = self.scan(extra_env={
            "OSS_AUDIT_REQUIRE_EXTRA": "1",
            "OSS_AUDIT_EXTRA_PATTERNS_FILE": str(extra_file),
        })
        self.assertNotEqual(flagged.returncode, 0)
        self.assertIn("[extra]", flagged.stderr)
        self.assertNotIn(term, flagged.stdout + flagged.stderr)

    def test_forbidden_dirs_suffixes_and_allowed_exceptions(self):
        # Allowed source logs path and gradle wrapper jar.
        ok_log_src = self.root / "desktop/ui/src/features/logs/LogsPage.tsx"
        ok_log_src.parent.mkdir(parents=True)
        ok_log_src.write_text("export const LogsPage = () => null;\n")
        ok_jar = self.root / "desktop/src-tauri/gen/android/gradle/wrapper/gradle-wrapper.jar"
        ok_jar.parent.mkdir(parents=True)
        ok_jar.write_bytes(b"PK\x00\x00synthetic")
        self.assertEqual(self.scan().returncode, 0)

        for rel in (
            "target/out",
            ".openidea/state.xml",
            "logs/kernel.log",
            "dist/app.apk",
            "desktop/src-tauri/binaries/st-kernel",
            "other/unreviewed.jar",
            "local.properties",
            "release.sig",
        ):
            with self.subTest(rel=rel):
                p = self.root / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_bytes(b"x\x00y" if rel.endswith(".jar") else b"synthetic")
                res = self.scan()
                self.assertNotEqual(res.returncode, 0)
                self.assertIn(rel, res.stderr)
                p.unlink()

    def test_managed_integration_block_and_unofficial_mirrors(self):
        md = self.root / "README.md"
        md.write_text("<!-- SHUTONG:INTEGRATION:START -->\n")
        res = self.scan()
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("[managed_rules_block]", res.stderr)
        md.unlink()

        for fname, mirror in (
            ("Cargo.lock", "https://rsproxy.cn/crates.io-index"),
            ("package-lock.json", "https://registry.npmmirror.com/pkg"),
            ("package-lock.json", "https://mirrors.tuna.tsinghua.edu.cn/npm/pkg"),
        ):
            with self.subTest(fname=fname, mirror=mirror):
                p = self.root / fname
                p.write_text(mirror + "\n")
                res = self.scan()
                self.assertNotEqual(res.returncode, 0)
                self.assertIn("[unofficial_mirror]", res.stderr)
                p.unlink()

    def test_ignored_artifacts_block_export(self):
        for name in ("auth.json", "oss_audit_identities", "oss_audit_extra.regex"):
            with self.subTest(name=name):
                artifact = self.root / name
                artifact.write_text("{}")
                self.assertNotEqual(self.scan().returncode, 0)
                artifact.unlink()

    def test_extended_im_x_platform_and_tunnel_rules_without_echo(self):
        cases = (
            ("telegram_token", "123456789:AA" + "aB1cD2eF3gH4iJ5kL6mN7oP8qR9sT0uVw"),
            ("telegram_url", "https://api.telegram.org/bot123456789:" + "AA" + "x" * 33),
            ("telegram_url", "https://t.me/+" + "synthInviteCode12345"),
            ("discord_webhook", "https://discord.com/api/webhooks/123456789012345678/" + "a" * 68),
            ("discord_token", "M" + "a" * 23 + "." + "b" * 6 + "." + "c" * 27),
            ("slack_app_token", "xapp-1-" + "A0123456789-1234567890123-abcdef"),
            ("x_bearer_token", "A" * 21 + "BcDeFgHiJkLmNoPqRsTuVwXyZ0123456789"),
            ("notify_token", "SCT12345T" + "a1b2c3d4e5f6g7h8i9j0k"),
            ("notify_token", "https://api.day.app/" + "abcdefgh12345678/hello"),
            ("notify_token", "syt_synthbot_" + "abcdef1234567890_Ab12Cd"),
            ("platform_token", "xai-" + "a1b2c3d4" * 5),
            ("platform_token", "gsk_" + "a1b2c3d4" * 6),
            ("platform_token", "cio" + "a" * 32),
            ("platform_token", "npm_" + "b" * 36),
            ("platform_token", "pypi-AgE" + "c" * 55),
            ("platform_token", "dckr_pat_" + "d1e2f3g4" * 3),
            ("platform_token", "sk_live_" + "e1f2g3h4" * 3),
            ("platform_token", "whsec_" + "f1g2h3i4" * 4),
            ("platform_token", "re_" + "g1h2i3j4" * 4),
            ("platform_token", "ntn_" + "h" * 42),
            ("platform_token", "lin_api_" + "i" * 40),
            ("platform_token", "figd_" + "j" * 40),
            ("aws_temp_key", "ASIA" + "0123456789ABCDEF"),
            ("auth_header_secret", "Authorization: Bearer " + "synthBearerValue0123456789abcdef"),
            ("minisign_secret", "minisign encrypted " + "secret key"),
            ("tunnel_domain", "myhost." + "ts.net"),
            ("tunnel_domain", "random-abc123." + "trycloudflare.com"),
        )
        for label, value in cases:
            with self.subTest(label=label, value=value[:12]):
                (self.root / "sample").write_text("line1\n" + value + "\n")
                result = self.scan()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"sample:2: [{label}]", result.stderr)
                self.assertNotIn(value, result.stderr + result.stdout)

    def test_extra_cred_files_oversize_and_cargo_license(self):
        for rel in (
            ".npmrc",
            ".netrc",
            ".cargo/credentials.toml",
            ".tauri/updater.key",
            ".DS_Store",
            "id_ed25519",
            "bot.session",
            "cache.sqlite3",
            "cert.p8",
            "app.mobileprovision",
        ):
            with self.subTest(rel=rel):
                p = self.root / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text("synthetic")
                res = self.scan()
                self.assertNotEqual(res.returncode, 0)
                self.assertIn(rel, res.stderr)
                p.unlink()

        big = self.root / "big.bin"
        big.write_bytes(b"a" * (2 * 1024 * 1024 + 1))
        res_big = self.scan()
        self.assertNotEqual(res_big.returncode, 0)
        self.assertIn("[oversized file > 2MiB]", res_big.stderr)
        big.unlink()

        cargo = self.root / "Cargo.toml"
        cargo.write_text('[package]\nname = "demo"\nversion = "0.1.0"\n')
        res_lic = self.scan()
        self.assertNotEqual(res_lic.returncode, 0)
        self.assertIn("[missing_apache_license]", res_lic.stderr)

        cargo.write_text('[package]\nname = "demo"\nlicense.workspace = true\n')
        self.assertEqual(self.scan().returncode, 0)

    def test_symlink_is_never_followed(self):
        (self.root / "link").symlink_to("absent")
        self.assertNotEqual(self.scan().returncode, 0)


if __name__ == "__main__":
    unittest.main()
