"""Exercise the real installer against disposable ad-hoc signed macOS apps."""

import contextlib
import io
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import client_versions as client


@unittest.skipUnless(sys.platform == "darwin", "requires macOS signing tools")
class ClientVersionsTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.app = self.root / client.APP

    def bundle(self, version):
        app = self.root / version / client.APP
        binary = app / "Contents/MacOS/Shutong"
        binary.parent.mkdir(parents=True)
        shutil.copy("/usr/bin/true", binary)
        with (app / "Contents/Info.plist").open("wb") as stream:
            plistlib.dump(dict(CFBundleIdentifier="com.shutong.desktop",
                               CFBundleExecutable="Shutong", CFBundlePackageType="APPL",
                               CFBundleShortVersionString=version), stream)
        subprocess.run(["/usr/bin/codesign", "--force", "--sign", "-", app], check=True)
        return str(app)

    def invoke(self, *args):
        with contextlib.redirect_stdout(io.StringIO()) as log:
            client.main(self.root, list(args))
        return log.getvalue()

    def test_history_restore_and_undo(self):
        for v in ["1.0.0", "1.1.0", "1.2.0", "1.3.0"]:
            self.invoke(self.bundle(v))
        backups = client.history(self.root)
        self.assertEqual(len(backups), 2)
        self.assertNotIn("1.0.0", self.invoke("--list"))
        self.invoke("--rollback", backups[-1].name[len(client.PREFIX):])
        self.assertEqual(client.verify(self.app), "1.1.0")
        self.invoke("--rollback")
        self.assertEqual(client.verify(self.app), "1.3.0")

    def test_invalid_selection_or_tampered_backup(self):
        self.invoke(self.bundle("1.0.0"))
        with self.assertRaises(ValueError):
            self.invoke("--rollback", "../bad")
        self.invoke(self.bundle("2.0.0"))
        backup = client.history(self.root)[0] / client.APP
        (backup / "Contents/Info.plist").write_bytes(b"invalid")
        with self.assertRaises(plistlib.InvalidFileException):
            self.invoke("--rollback")
        self.assertEqual(client.verify(self.app), "2.0.0")

    def test_failed_swap_restores_current_app(self):
        self.invoke(self.bundle("1.0.0"))
        rename = Path.rename

        def fail_stage(path, dest):
            if path.parent.name.startswith(".shutong-install."):
                raise OSError("simulated rename failure")
            return rename(path, dest)

        with patch.object(Path, "rename", fail_stage), self.assertRaises(OSError):
            self.invoke(self.bundle("2.0.0"))
        self.assertEqual(client.verify(self.app), "1.0.0")


if __name__ == "__main__":
    unittest.main()
