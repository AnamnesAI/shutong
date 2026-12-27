#!/usr/bin/env python3
"""Release manifest, minisign metadata, archive inspection, and checksum helper."""

from __future__ import annotations

import argparse
import base64
import datetime
import hashlib
import json
import re
import sys
import tarfile
from pathlib import Path

REQUIRED_APP_BINS = ("st-kernel", "st-cli", "st-mcp")


def _decode_b64_text(raw: str, label: str) -> str:
    try:
        return base64.b64decode(raw.strip(), validate=True).decode("utf-8")
    except Exception as exc:
        raise ValueError(f"Failed to base64-decode {label}: {exc}") from exc


def _parse_pubkey_from_tauri_conf(tauri_conf_path: Path) -> tuple[str, bytes]:
    data = json.loads(tauri_conf_path.read_text(encoding="utf-8"))
    pub_b64 = (
        data.get("plugins", {}).get("updater", {}).get("pubkey", "")
        if isinstance(data, dict)
        else ""
    )
    if not isinstance(pub_b64, str) or not pub_b64.strip():
        raise ValueError(f"Missing plugins.updater.pubkey in {tauri_conf_path}")

    decoded_text = _decode_b64_text(pub_b64, "tauri.conf.json plugins.updater.pubkey")
    lines = [line.rstrip("\r") for line in decoded_text.splitlines() if line.strip()]
    if len(lines) < 2:
        raise ValueError("Decoded minisign public key has fewer than 2 lines")
    try:
        raw_pub = base64.b64decode(lines[1].strip(), validate=True)
    except Exception as exc:
        raise ValueError(f"Failed to base64-decode minisign public key body: {exc}") from exc
    if len(raw_pub) < 42:
        raise ValueError(f"Minisign public key body too short: {len(raw_pub)} bytes")
    return decoded_text.rstrip("\n") + "\n", raw_pub[2:10]


def _parse_sig_file(sig_path: Path) -> tuple[str, str, bytes, str]:
    sig_b64 = sig_path.read_text(encoding="utf-8").strip()
    if not sig_b64:
        raise ValueError(f"Empty signature file: {sig_path}")
    decoded_text = _decode_b64_text(sig_b64, str(sig_path))
    lines = [line.rstrip("\r") for line in decoded_text.splitlines() if line.strip()]
    if len(lines) < 4:
        raise ValueError(f"Decoded minisign signature has fewer than 4 lines: {sig_path}")
    try:
        raw_sig = base64.b64decode(lines[1].strip(), validate=True)
    except Exception as exc:
        raise ValueError(f"Failed to base64-decode minisign signature body: {exc}") from exc
    if len(raw_sig) < 74:
        raise ValueError(f"Minisign signature body too short: {len(raw_sig)} bytes")
    trusted_comment = lines[2]
    return sig_b64, decoded_text.rstrip("\n") + "\n", raw_sig[2:10], trusted_comment


def verify_sig_metadata(
    tauri_conf_path: Path, sig_path: Path, expected_version: str | None = None
) -> tuple[str, str, str]:
    _, pub_key_id = _parse_pubkey_from_tauri_conf(tauri_conf_path)
    sig_b64, _, sig_key_id, trusted_comment = _parse_sig_file(sig_path)

    pub_hex = pub_key_id[::-1].hex().upper()
    sig_hex = sig_key_id[::-1].hex().upper()
    if sig_key_id != pub_key_id:
        raise ValueError(
            f"Minisign key ID mismatch: signature has {sig_hex}, tauri.conf.json expects {pub_hex}"
        )

    if expected_version:
        tokens = re.split(r"\s+", trusted_comment.strip())
        if (
            f"version:{expected_version}" not in tokens
            and f"app_version:{expected_version}" not in tokens
        ):
            raise ValueError(
                f"Signature trusted comment does not bind version '{expected_version}': {trusted_comment}"
            )

    return sig_b64, sig_hex, trusted_comment


def inspect_app_tar(archive_path: Path) -> list[str]:
    if not archive_path.is_file():
        raise ValueError(f"Archive not found: {archive_path}")

    found: dict[str, str] = {}
    with tarfile.open(archive_path, mode="r:gz") as tf:
        for member in tf.getmembers():
            raw_name = member.name
            if raw_name.startswith("/"):
                raise ValueError(f"Unsafe absolute archive path: {raw_name}")
            norm = raw_name[2:] if raw_name.startswith("./") else raw_name
            parts = norm.split("/")
            if ".." in parts:
                raise ValueError(f"Unsafe path traversal in archive: {raw_name}")

            if (
                len(parts) == 4
                and parts[0] == "Shutong.app"
                and parts[1] == "Contents"
                and parts[2] == "MacOS"
                and parts[3] in REQUIRED_APP_BINS
            ):
                bin_name = parts[3]
                if member.issym() or member.islnk() or not member.isreg():
                    raise ValueError(
                        f"Archive entry for {bin_name} must be a regular file (links rejected): {raw_name}"
                    )
                if bin_name in found:
                    raise ValueError(f"Duplicate archive entry for binary '{bin_name}'")
                found[bin_name] = raw_name

    missing = [name for name in REQUIRED_APP_BINS if name not in found]
    if missing:
        raise ValueError(
            "App archive missing required Shutong.app/Contents/MacOS binaries: "
            + ", ".join(missing)
        )
    return [found[name] for name in REQUIRED_APP_BINS]


def generate_latest_json(
    repo: str,
    tag: str,
    version: str,
    dist_dir: Path,
    tauri_conf_path: Path,
    pub_date: str | None = None,
) -> Path:
    tar_name = f"Shutong_{version}_aarch64.app.tar.gz"
    tar_path = dist_dir / tar_name
    sig_path = dist_dir / f"{tar_name}.sig"
    if not tar_path.is_file():
        raise ValueError(f"Missing updater archive: {tar_path}")
    if not sig_path.is_file():
        raise ValueError(f"Missing updater signature: {sig_path}")

    inspect_app_tar(tar_path)
    sig_b64, _, _ = verify_sig_metadata(
        tauri_conf_path, sig_path, expected_version=version
    )

    if not pub_date:
        pub_date = datetime.datetime.now(datetime.timezone.utc).strftime(
            "%Y-%m-%dT%H:%M:%SZ"
        )

    manifest = {
        "version": version,
        "notes": f"Shutong {tag}",
        "pub_date": pub_date,
        "platforms": {
            "darwin-aarch64": {
                "signature": sig_b64,
                "url": f"https://github.com/{repo}/releases/download/{tag}/{tar_name}",
            }
        },
    }
    out_path = dist_dir / "latest.json"
    out_path.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    return out_path


def _sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def generate_checksums(dist_dir: Path, required: list[str] | None = None) -> Path:
    if not dist_dir.is_dir():
        raise ValueError(f"Distribution directory does not exist: {dist_dir}")

    for req in required or []:
        if not (dist_dir / req).is_file():
            raise ValueError(f"Required release asset missing in {dist_dir}: {req}")

    names = sorted(
        (
            p.name
            for p in dist_dir.iterdir()
            if p.is_file() and p.name != "SHA256SUMS.txt"
        ),
        key=lambda n: n.encode("utf-8"),
    )
    if not names:
        raise ValueError(f"No asset files found in {dist_dir}")

    lines = [f"{_sha256_file(dist_dir / name)}  {name}" for name in names]
    sums_path = dist_dir / "SHA256SUMS.txt"
    sums_path.write_text("\n".join(lines) + "\n", encoding="utf-8")

    # Immediately re-read and verify every line written.
    for line in sums_path.read_text(encoding="utf-8").splitlines():
        digest, name = line.split("  ", 1)
        actual = _sha256_file(dist_dir / name)
        if actual != digest:
            raise ValueError(f"Checksum self-verification failed for {name}")
    return sums_path


def decode_minisign(
    tauri_conf_path: Path, sig_path: Path, pub_out: Path, sig_out: Path
) -> tuple[str, str]:
    pub_text, _ = _parse_pubkey_from_tauri_conf(tauri_conf_path)
    _, sig_text, _, trusted_comment = _parse_sig_file(sig_path)
    _, key_id_hex, _ = verify_sig_metadata(tauri_conf_path, sig_path)
    pub_out.parent.mkdir(parents=True, exist_ok=True)
    sig_out.parent.mkdir(parents=True, exist_ok=True)
    pub_out.write_text(pub_text, encoding="utf-8")
    sig_out.write_text(sig_text, encoding="utf-8")
    return key_id_hex, trusted_comment


def render_notes(
    version: str,
    tag: str,
    provenance: str,
    run_url: str | None = None,
    key_id: str = "85C6AB6526BD2FC0",
) -> str:
    lines = [
        "## Install / Verification",
        "",
        "- **Verify checksums**:",
        "  ```bash",
        "  sha256sum -c SHA256SUMS.txt   # Linux",
        "  shasum -a 256 -c SHA256SUMS.txt   # macOS",
        "  ```",
        "- **macOS (Apple Silicon, ad-hoc signed)**:",
        "  If Gatekeeper blocks the first launch of the unsigned open-source DMG build, remove the quarantine attribute after verifying `SHA256SUMS.txt`:",
        "  ```bash",
        "  xattr -dr com.apple.quarantine /Applications/Shutong.app",
        "  ```",
        f"- **Artifacts ({version})**:",
    ]

    if provenance == "linux-only-draft":
        lines.extend(
            [
                f"  - `shutong-linux-x86_64-v{version}.tar.gz` — Linux x86_64 full suite (`st-kernel`, `st-cli`, `st-mcp`)",
                f"  - `shutong-cli-linux-x86_64-v{version}.tar.gz` — Linux x86_64 lightweight client (`st-cli`, `st-mcp`, `setup.sh`)",
                "  - *(Draft awaiting macOS arm64 artifacts & updater signature finalization)*",
            ]
        )
    else:
        lines.extend(
            [
                f"  - `Shutong_{version}_aarch64.dmg` — macOS Apple Silicon Desktop App",
                f"  - `Shutong_{version}_aarch64.app.tar.gz` / `.sig` / `latest.json` — Tauri signed updater artifacts (`darwin-aarch64`, minisign key ID `{key_id}`)",
                f"  - `shutong-macos-arm64-v{version}.tar.gz` — macOS Apple Silicon full suite (`st-kernel`, `st-cli`, `st-mcp`)",
                f"  - `shutong-cli-macos-arm64-v{version}.tar.gz` — macOS Apple Silicon lightweight client (`st-cli`, `st-mcp`, `setup.sh`)",
                f"  - `shutong-linux-x86_64-v{version}.tar.gz` — Linux x86_64 full suite (`st-kernel`, `st-cli`, `st-mcp`)",
                f"  - `shutong-cli-linux-x86_64-v{version}.tar.gz` — Linux x86_64 lightweight client (`st-cli`, `st-mcp`, `setup.sh`)",
                "  - `SHA256SUMS.txt` — SHA-256 checksums for all assets",
            ]
        )

    lines.extend(["", "## Build Provenance", ""])
    run_ref = f" ([workflow run]({run_url}))" if run_url else ""
    if provenance == "ci":
        lines.append(
            f"- Built and packaged by GitHub Actions `release.yml` for `{tag}`{run_ref}, with Tauri updater artifacts cryptographically verified against `{key_id}`."
        )
    elif provenance == "hybrid":
        lines.extend(
            [
                f"- **macOS arm64**: Built from clean tagged source `{tag}` via `scripts/build_macos_release_local.sh` with path remapping and binary leak checks.",
                f"- **Linux x86_64 & updater finalization**: Built and verified by GitHub Actions `release.yml`{run_ref}; updater archive verified against minisign key ID `{key_id}`.",
            ]
        )
    elif provenance == "linux-only-draft":
        lines.extend(
            [
                f"- **Linux x86_64**: Built by GitHub Actions `release.yml` for `{tag}`{run_ref}.",
                "- **macOS arm64**: Pending local build upload and `finalize-draft` verification.",
            ]
        )
    else:
        raise ValueError(f"Unknown provenance mode: {provenance}")

    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Shutong release manifest & verification helper")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_sig = sub.add_parser("verify-sig-metadata", help="Verify .sig key ID and version metadata")
    p_sig.add_argument("--tauri-conf", required=True, type=Path)
    p_sig.add_argument("--sig-file", required=True, type=Path)
    p_sig.add_argument("--expected-version", default=None)

    p_tar = sub.add_parser("inspect-app-tar", help="Verify .app.tar.gz contains safe Shutong binaries")
    p_tar.add_argument("--archive", required=True, type=Path)

    p_lat = sub.add_parser("generate-latest-json", help="Verify and generate Tauri latest.json")
    p_lat.add_argument("--repo", required=True)
    p_lat.add_argument("--tag", required=True)
    p_lat.add_argument("--version", required=True)
    p_lat.add_argument("--dist-dir", required=True, type=Path)
    p_lat.add_argument("--tauri-conf", required=True, type=Path)
    p_lat.add_argument("--pub-date", default=None)

    p_sum = sub.add_parser("generate-checksums", help="Generate and verify SHA256SUMS.txt")
    p_sum.add_argument("--dist-dir", required=True, type=Path)
    p_sum.add_argument("--require", action="append", default=[])

    p_dec = sub.add_parser("decode-minisign", help="Decode pubkey and .sig for minisign CLI verification")
    p_dec.add_argument("--tauri-conf", required=True, type=Path)
    p_dec.add_argument("--sig-file", required=True, type=Path)
    p_dec.add_argument("--pub-out", required=True, type=Path)
    p_dec.add_argument("--sig-out", required=True, type=Path)

    p_notes = sub.add_parser("render-notes", help="Render release notes markdown")
    p_notes.add_argument("--version", required=True)
    p_notes.add_argument("--tag", required=True)
    p_notes.add_argument("--out", required=True, type=Path)
    p_notes.add_argument(
        "--provenance", choices=("ci", "hybrid", "linux-only-draft"), default="ci"
    )
    p_notes.add_argument("--run-url", default=None)
    p_notes.add_argument("--key-id", default="85C6AB6526BD2FC0")

    args = parser.parse_args(argv)
    try:
        if args.cmd == "verify-sig-metadata":
            _, key_id, comment = verify_sig_metadata(
                args.tauri_conf, args.sig_file, args.expected_version
            )
            print(f"SIG_METADATA_OK key_id={key_id} comment={comment}")
        elif args.cmd == "inspect-app-tar":
            entries = inspect_app_tar(args.archive)
            print("APP_TAR_OK " + " ".join(entries))
        elif args.cmd == "generate-latest-json":
            out = generate_latest_json(
                args.repo,
                args.tag,
                args.version,
                args.dist_dir,
                args.tauri_conf,
                args.pub_date,
            )
            print(f"GENERATED_LATEST_JSON {out}")
        elif args.cmd == "generate-checksums":
            out = generate_checksums(args.dist_dir, args.require)
            print(f"GENERATED_CHECKSUMS {out}")
        elif args.cmd == "decode-minisign":
            key_id, _ = decode_minisign(
                args.tauri_conf, args.sig_file, args.pub_out, args.sig_out
            )
            print(f"DECODED_MINISIGN key_id={key_id}")
        elif args.cmd == "render-notes":
            content = render_notes(
                args.version,
                args.tag,
                args.provenance,
                args.run_url,
                args.key_id,
            )
            args.out.parent.mkdir(parents=True, exist_ok=True)
            args.out.write_text(content, encoding="utf-8")
            print(f"RENDERED_NOTES {args.out}")
    except Exception as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
