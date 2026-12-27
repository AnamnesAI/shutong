#!/usr/bin/env python3
"""Unit tests for scripts/release_manifest.py."""

from __future__ import annotations

import base64
import io
import json
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import release_manifest as rm  # noqa: E402


def _make_pubkey_b64(key_id_le: bytes) -> str:
    raw = b"Ed" + key_id_le + (b"\x11" * 32)
    comment = f"untrusted comment: minisign public key: {key_id_le[::-1].hex().upper()}"
    text = f"{comment}\n{base64.b64encode(raw).decode('ascii')}\n"
    return base64.b64encode(text.encode("utf-8")).decode("ascii")


def _make_sig_b64(key_id_le: bytes, version: str, file_name: str = "Shutong.app.tar.gz") -> str:
    raw = b"ED" + key_id_le + (b"\x22" * 64)
    text = (
        "untrusted comment: signature from tauri secret key\n"
        f"{base64.b64encode(raw).decode('ascii')}\n"
        f"trusted comment: timestamp:1700000000\tfile:{file_name}\tversion:{version}\n"
        f"{base64.b64encode(b'global').decode('ascii')}\n"
    )
    return base64.b64encode(text.encode("utf-8")).decode("ascii")


def _write_app_tar(
    path: Path,
    bins: tuple[str, ...] = ("st-kernel", "st-cli", "st-mcp"),
    symlink_bin: str | None = None,
    extra_entry: str | None = None,
    duplicate_bin: str | None = None,
) -> None:
    with tarfile.open(path, "w:gz") as tf:
        for name in bins:
            info = tarfile.TarInfo(f"Shutong.app/Contents/MacOS/{name}")
            if symlink_bin == name:
                info.type = tarfile.SYMTYPE
                info.linkname = "/bin/sh"
                tf.addfile(info)
            else:
                payload = f"bin-{name}".encode("utf-8")
                info.size = len(payload)
                tf.addfile(info, io.BytesIO(payload))
        if duplicate_bin:
            info = tarfile.TarInfo(f"./Shutong.app/Contents/MacOS/{duplicate_bin}")
            payload = b"dup"
            info.size = len(payload)
            tf.addfile(info, io.BytesIO(payload))
        if extra_entry:
            info = tarfile.TarInfo(extra_entry)
            payload = b"bad"
            info.size = len(payload)
            tf.addfile(info, io.BytesIO(payload))


class ReleaseManifestTest(unittest.TestCase):
    def setUp(self) -> None:
        self.key_id_le = bytes.fromhex("C02FBD2665ABC685")  # big-endian 85C6AB6526BD2FC0

    def test_verify_sig_metadata_matches_and_rejects_mismatch(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            d = Path(td)
            conf = d / "tauri.conf.json"
            conf.write_text(
                json.dumps({"plugins": {"updater": {"pubkey": _make_pubkey_b64(self.key_id_le)}}}),
                encoding="utf-8",
            )
            sig = d / "app.sig"
            sig.write_text(_make_sig_b64(self.key_id_le, "0.6.238-beta.10"), encoding="utf-8")

            _, key_hex, comment = rm.verify_sig_metadata(conf, sig, "0.6.238-beta.10")
            self.assertEqual(key_hex, "85C6AB6526BD2FC0")
            self.assertIn("version:0.6.238-beta.10", comment)

            with self.assertRaises(ValueError):
                rm.verify_sig_metadata(conf, sig, "0.6.238-beta.1")

            other_sig = d / "other.sig"
            other_sig.write_text(
                _make_sig_b64(bytes.fromhex("0011223344556677"), "0.6.238-beta.10"),
                encoding="utf-8",
            )
            with self.assertRaises(ValueError):
                rm.verify_sig_metadata(conf, other_sig, "0.6.238-beta.10")

    def test_inspect_app_tar_validates_binaries_and_rejects_unsafe(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            d = Path(td)
            good = d / "good.app.tar.gz"
            _write_app_tar(good)
            self.assertEqual(len(rm.inspect_app_tar(good)), 3)

            missing = d / "missing.app.tar.gz"
            _write_app_tar(missing, bins=("st-kernel", "st-cli"))
            with self.assertRaises(ValueError):
                rm.inspect_app_tar(missing)

            sym = d / "sym.app.tar.gz"
            _write_app_tar(sym, symlink_bin="st-mcp")
            with self.assertRaises(ValueError):
                rm.inspect_app_tar(sym)

            trav = d / "trav.app.tar.gz"
            _write_app_tar(trav, extra_entry="../escape")
            with self.assertRaises(ValueError):
                rm.inspect_app_tar(trav)

            dup = d / "dup.app.tar.gz"
            _write_app_tar(dup, duplicate_bin="st-cli")
            with self.assertRaises(ValueError):
                rm.inspect_app_tar(dup)

    def test_generate_latest_json_and_checksums_and_decode(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            d = Path(td)
            dist = d / "dist"
            dist.mkdir()
            ver = "0.6.238-beta.11"
            tag = f"v{ver}"

            conf = d / "tauri.conf.json"
            conf.write_text(
                json.dumps({"plugins": {"updater": {"pubkey": _make_pubkey_b64(self.key_id_le)}}}),
                encoding="utf-8",
            )
            tar_name = f"Shutong_{ver}_aarch64.app.tar.gz"
            _write_app_tar(dist / tar_name)
            (dist / f"{tar_name}.sig").write_text(
                _make_sig_b64(self.key_id_le, ver, tar_name), encoding="utf-8"
            )
            (dist / f"Shutong_{ver}_aarch64.dmg").write_bytes(b"dmg")

            latest = rm.generate_latest_json(
                "AnamnesAI/shutong",
                tag,
                ver,
                dist,
                conf,
                pub_date="2026-12-27T12:00:00Z",
            )
            parsed = json.loads(latest.read_text(encoding="utf-8"))
            self.assertEqual(parsed["version"], ver)
            self.assertEqual(parsed["pub_date"], "2026-12-27T12:00:00Z")
            self.assertEqual(
                parsed["platforms"]["darwin-aarch64"]["url"],
                f"https://github.com/AnamnesAI/shutong/releases/download/{tag}/{tar_name}",
            )

            pub_out = d / "decoded.pub"
            sig_out = d / "decoded.sig"
            key_hex, _ = rm.decode_minisign(conf, dist / f"{tar_name}.sig", pub_out, sig_out)
            self.assertEqual(key_hex, "85C6AB6526BD2FC0")
            self.assertIn("minisign public key", pub_out.read_text(encoding="utf-8"))
            self.assertEqual(len(sig_out.read_text(encoding="utf-8").splitlines()), 4)

            sums = rm.generate_checksums(dist, required=[tar_name, "latest.json"])
            sum_lines = sums.read_text(encoding="utf-8").splitlines()
            self.assertEqual(len(sum_lines), 4)
            names = [line.split("  ", 1)[1] for line in sum_lines]
            self.assertEqual(names, sorted(names, key=lambda n: n.encode("utf-8")))

            with self.assertRaises(ValueError):
                rm.generate_checksums(dist, required=["missing-asset.tar.gz"])

    def test_render_notes_variants(self) -> None:
        for mode in ("ci", "hybrid", "linux-only-draft"):
            notes = rm.render_notes("0.6.238-beta.11", "v0.6.238-beta.11", mode)
            self.assertIn("## Install / Verification", notes)
            self.assertIn("## Build Provenance", notes)
            self.assertIn("0.6.238-beta.11", notes)


if __name__ == "__main__":
    unittest.main()
