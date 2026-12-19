#!/usr/bin/env bash
# Audit tracked and untracked-non-ignored repository files for leaked secrets,
# private keys, real machine user paths, domestic lockfile mirrors, and optional
# local blocklist patterns before OSS release.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
EXTRA_FILE="${OSS_AUDIT_EXTRA_PATTERNS_FILE:-$HOME/.config/shutong/oss_audit_extra.regex}"

python3 - "$ROOT" "$EXTRA_FILE" "$@" <<'PY'
import hashlib
import os
import re
import subprocess
import sys
from pathlib import Path

root = Path(sys.argv[1])
extra_path = Path(sys.argv[2]).expanduser()

def git(*args):
    return subprocess.check_output(["git", "-C", str(root), *args])

mode = sys.argv[3:]
if mode == ["--history"]:
    if git("branch", "--show-current").strip() != b"main":
        sys.exit("OSS release requires main. Never publish all refs.")
    # Optional local allowlist: one SHA-256 digest of the exact Git "Name <email>"
    # per line, without the trailing newline. Never infer approval from HEAD or git config.
    identities = Path.home() / ".config/shutong/oss_audit_identities"
    approved = set()
    try:
        entries = identities.read_text(encoding="ascii").splitlines()
    except FileNotFoundError:
        entries = []  # Without a local allowlist, only noreply addresses pass.
    except (OSError, UnicodeError):
        sys.exit("OSS history BLOCKED: cannot read local identity allowlist.")
    for entry in entries:
        entry = entry.strip()
        if not entry or entry.startswith("#"):
            continue
        if not re.fullmatch(r"[a-fA-F0-9]{64}", entry):
            sys.exit("OSS history BLOCKED: invalid identity fingerprint in local allowlist.")
        approved.add(entry.lower())
    noreply = re.compile(rb"[^@\s]+@(?:users\.noreply\.github\.com|noreply\.[\w.-]+)", re.I)
    fields = git("log", "-z", "--format=%an%x00%ae%x00%cn%x00%ce", "HEAD").split(b"\0")
    if fields.pop() or not fields or len(fields) % 4:
        sys.exit("OSS history BLOCKED: missing or malformed identities.")
    for name, email in zip(fields[::2], fields[1::2]):
        identity = hashlib.sha256(name + b" <" + email + b">").hexdigest()
        if identity not in approved and not noreply.fullmatch(email):
            sys.exit("OSS history BLOCKED: unapproved author or committer in main history.")
    print("OSS history identities passed (main only).")
    sys.exit(0)
elif len(mode) == 2 and mode[0] == "--tree":
    root = Path(mode[1]).resolve(strict=True)
    if not root.is_dir() or (root / ".git").exists():
        sys.exit("Expected an extracted source tree without Git metadata")
    paths = sorted(p.relative_to(root).as_posix() for p in root.rglob("*") if p.is_file() or p.is_symlink())
elif not mode:
    paths = sorted(os.fsdecode(p) for p in git("ls-files", "-z", "--cached", "--others",
                                               "--exclude-standard").split(b"\x00") if p)
else:
    sys.exit("Usage: oss_audit.sh [--tree DIR | --history]")
if not paths:
    sys.exit("No source files to audit")

generic_rules = [
    ("personal_email", re.compile(r"[\w.+-]+@(?:gmail|hotmail|outlook|qq|163|icloud|yahoo)\.(?:com|cn)\b", re.I)),
    ("private_ip", re.compile(r"(?<![\w.])(?:10\.\d{1,3}|192\.168|172\.(?:1[6-9]|2\d|3[01]))(?:\.\d{1,3}){2}(?![\w.])")),
    ("windows_home", re.compile(r"(?i)[a-z]:[\\/]+Users[\\/]+(?!alice\b|bob\b|someone\b|user\b|x\b|test\b|demo\b)[\w.-]+")),
    ("access_token", re.compile(r"\b(?:github_pat_|glpat-|gh[ousr]_|xox[baprs]-|hf_)[a-zA-Z0-9_-]{20,}")),

    ("private_key", re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----")),
    ("github_pat", re.compile(r"\bghp_[A-Za-z0-9]{20,}\b")),
    ("aws_key", re.compile(r"\bAKIA[0-9A-Z]{16}\b")),
    # Require at least one digit so CSS/UI prefixes like sk-image-... do not match.
    ("api_secret", re.compile(r"(?<![A-Za-z0-9-])sk-(?=[A-Za-z0-9-]*\d)[A-Za-z0-9-]{20,}\b")),
    # Catch real local machine home directories while ignoring test placeholders.
    (
        "user_home_path",
        re.compile(
            r"(?<![A-Za-z0-9_/-])(?:"
            r"/Users/(?!alice\b|bob\b|someone\b|user\b|nobody\b|xxx\b|x\b|a\b|v\b|you\b|username\b|yourname\b|demo\b|test\b|dev\b|AGENTS\.md\b|\.\.\.|<[^>]+>|/|\"|'|\s)[A-Za-z0-9_.-]+|"
            r"/home/(?!alice\b|bob\b|someone\b|user\b|nobody\b|xxx\b|x\b|a\b|v\b|you\b|username\b|yourname\b|demo\b|test\b|dev\b|kernel\.db\b|models\b|\.\.\.|<[^>]+>|/|\"|'|\s)[A-Za-z0-9_.-]+)"
        ),
    ),
    (
        "real_uuid",
        re.compile(
            r"(?<![0-9a-fA-F])[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}(?![0-9a-fA-F])"
        ),
    ),
]

benign_sk_prefixes = (
    "sk-" "proj-abcdefghijklmnopqrstuvwxyz0123456789",
    "sk-" "ant-aaaaaaaaaaaaaaaaaaaaaaaaaask-" "1234567890123456789012",
)
synthetic_uuid_re = re.compile(
    r"^(?:00000000|11111111|22222222|12345678|aaaaaaaa|bbbbbbbb|deadbeef)-",
    re.IGNORECASE,
)

extra_re = None
if extra_path.is_file():
    terms = [
        line.strip()
        for line in extra_path.read_text(encoding="utf-8", errors="ignore").splitlines()
        if line.strip() and not line.lstrip().startswith("#")
    ]
    if terms:
        extra_re = re.compile("(?:" + "|".join(terms) + ")", re.IGNORECASE)

managed_block_re = re.compile(r"<!--\s*SHUTONG:(?:RULES|SKILLS):START\b")

hits = []
for rel in paths:
    fpath = root / rel
    if (fpath.is_symlink() or not fpath.is_file() or root not in fpath.resolve().parents
            or fpath.name.lower() in {"jdbc.properties", "clickhouse.properties", "redis.properties"}
            or any(part in {".git", "data"} for part in fpath.parts[len(root.parts):])
            or (rel.startswith("corpus/") and rel not in {"corpus/README.md", "corpus/raw/.gitkeep", "corpus/parsed/.gitkeep"})
            or fpath.name in {"team_rules.md", "frozen-manifest.json", "eval-trend.jsonl", "auth.json", "tokens.json"}
            or fpath.name.lower() in {"oss_audit_identities", "oss_audit_extra.regex", "cli_token", "keystore.properties", "client.json", ".env", "model.lock"}
            or fpath.name.lower().startswith(".env.")
            or fpath.suffix.lower() in {".db", ".db-shm", ".db-wal", ".pem", ".key", ".p12", ".jks", ".keystore"}):
        hits.append(f"{rel}: [excluded or missing file]")
        continue
    raw = fpath.read_bytes()
    if b"\x00" in raw[:4096]:
        if fpath.suffix.lower() not in {".png", ".jpg", ".jpeg", ".webp", ".ico", ".icns", ".jar"}:
            hits.append(f"{rel}: [unreviewed binary]")
        continue
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError:
        hits.append(f"{rel}: [unreadable text]")
        continue
    is_lock = rel.endswith(("package-lock.json", "Cargo.lock"))
    is_svg = rel.endswith(".svg")
    is_md = rel.endswith(".md")
    for lineno, line in enumerate(text.splitlines(), 1):
        if is_lock and "registry.npmmirror.com" in line:
            hits.append(f"{rel}:{lineno}: [npmmirror]")
        if is_md and managed_block_re.search(line):
            hits.append(f"{rel}:{lineno}: [managed_rules_block]")
        for rule_name, rx in generic_rules:
            if rule_name == "real_uuid" and (is_lock or is_svg):
                continue
            for m in rx.finditer(line):
                val = m.group(0)
                if rule_name == "private_ip" and (
                    (rel == "desktop/src/alias.rs" and "url_guard(" in line and ".is_err()" in line)
                    or (rel == "desktop/src/session_index.rs" and val == "192.168." + "1.42")
                ):
                    continue
                if rule_name == "api_secret" and val in benign_sk_prefixes:
                    continue
                if rule_name == "real_uuid" and synthetic_uuid_re.match(val):
                    continue
                hits.append(f"{rel}:{lineno}: [{rule_name}]")
        if extra_re is not None:
            m = extra_re.search(line)
            if m:
                hits.append(f"{rel}:{lineno}: [extra]")

if hits:
    print(f"OSS audit FAILED: {len(hits)} match(es) found:", file=sys.stderr)
    for h in hits[:100]:
        print(" ", h, file=sys.stderr)
    sys.exit(1)

extra_note = " (+ private ruleset loaded)" if extra_re is not None else ""
print(f"OSS audit PASSED: scanned {len(paths)} files{extra_note}, 0 forbidden matches.")
PY
