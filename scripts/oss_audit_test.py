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

    def scan(self):
        script = Path(__file__).with_name("oss_audit.sh")
        return subprocess.run(
            ["bash", str(script), "--tree", str(self.root)],
            env=dict(os.environ, OSS_AUDIT_EXTRA_PATTERNS_FILE=str(self.root / "absent")),
            capture_output=True, text=True, check=False,
        )

    def history(self, *emails, branch="main"):
        # Simulate Git output without creating any commits or using local identities.
        stub = self.root / "git"
        stub.write_text(
            "#!/bin/bash\n"
            'case "$3" in\n'
            '  branch) echo "$TEST_BRANCH" ;;\n'
            '  log) for email in $TEST_EMAILS; do printf "Example\\0%s\\0" "$email"; done ;;\n'
            '  *) exit 2 ;;\n'
            'esac\n'
        )
        stub.chmod(0o700)
        return subprocess.run(
            ["bash", str(Path(__file__).with_name("oss_audit.sh")), "--history"],
            env=dict(os.environ, HOME=str(self.root), PATH=str(self.root) + os.pathsep + os.environ["PATH"],
                     TEST_BRANCH=branch, TEST_EMAILS=" ".join(emails)),
            capture_output=True, text=True, check=False,
        )

    def test_history_noreply_and_branch(self):
        public = "alice@users.noreply.github.com"
        self.assertEqual(self.history(public, public).returncode, 0)
        self.assertNotEqual(self.history(public, public, branch="other").returncode, 0)
        self.assertNotEqual(self.history().returncode, 0)

    def test_history_rejects_unapproved_author_or_committer(self):
        public = "alice@users.noreply.github.com"
        other = "bob@example.com"
        for pair in [(other, public), (public, other)]:
            result = self.history(public, public, *pair)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("unapproved", result.stderr)
            self.assertNotIn(other, result.stdout + result.stderr)

    def test_local_identity_requires_exact_name_and_email(self):
        email = "bob@example.com"
        allowlist = self.root / ".config/shutong/oss_audit_identities"
        allowlist.parent.mkdir(parents=True)
        self.assertNotEqual(self.history(email, email).returncode, 0)
        wrong = hashlib.sha256(f"Other <{email}>".encode()).hexdigest()
        allowlist.write_text(wrong + "\n")
        self.assertNotEqual(self.history(email, email).returncode, 0)
        approved = hashlib.sha256(f"Example <{email}>".encode()).hexdigest()
        allowlist.write_text(f"# local identities\n{wrong}\n{approved}\n")
        self.assertEqual(self.history(email, email).returncode, 0)
        self.assertNotEqual(self.history(email, "alice@example.com").returncode, 0)

    def test_malformed_allowlist_fails_without_echo(self):
        allowlist = self.root / ".config/shutong/oss_audit_identities"
        allowlist.parent.mkdir(parents=True)
        allowlist.write_text("invalid-entry")
        public = "alice@users.noreply.github.com"
        result = self.history(public, public)
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("invalid-entry", result.stdout + result.stderr)

    def test_generic_examples(self):
        (self.root / "sample").write_text("http://127.0.0.1:8431 example.com 198.51.100.1 /Users/alice")
        self.assertEqual(self.scan().returncode, 0)

    def test_report_never_echoes_matches(self):
        for value in ("ghp_" + "x" * 22, "10." + "1.2.3", "/Users/" + "fixture_account",
                      "C:" + "\\Users\\" + "fixture_account", "-----BEGIN " + "PRIVATE KEY-----"):
            with self.subTest(kind=value[:2]):
                (self.root / "sample").write_text("example\n" + value)
                result = self.scan()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("sample:2:", result.stderr)
                self.assertNotIn(value, result.stderr + result.stdout)

    def test_ignored_artifacts_block_export(self):
        for name in ("auth.json", "oss_audit_identities", "oss_audit_extra.regex"):
            with self.subTest(name=name):
                artifact = self.root / name
                artifact.write_text("{}")
                self.assertNotEqual(self.scan().returncode, 0)
                artifact.unlink()

    def test_symlink_is_never_followed(self):
        (self.root / "link").symlink_to("absent")
        self.assertNotEqual(self.scan().returncode, 0)


if __name__ == "__main__":
    unittest.main()
