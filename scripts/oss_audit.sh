#!/usr/bin/env bash
# Audit tracked and untracked-non-ignored repository files (and main commit history)
# for leaked secrets, private keys, real machine user paths, unofficial lockfile
# mirrors, forbidden build/runtime artifacts, and optional local blocklist patterns.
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
require_extra = os.environ.get("OSS_AUDIT_REQUIRE_EXTRA", "").strip() not in ("", "0", "false", "False")


def git(*args):
    return subprocess.check_output(["git", "-C", str(root), *args])


generic_rules = [
    ("personal_email", re.compile(r"[\w.+-]+@(?:gmail|hotmail|outlook|qq|163|icloud|yahoo)\.(?:com|cn)\b", re.I)),
    ("private_ip", re.compile(r"(?<![\w.])(?:10\.\d{1,3}|192\.168|172\.(?:1[6-9]|2\d|3[01]))(?:\.\d{1,3}){2}(?![\w.])")),
    ("cgnat_ip", re.compile(r"(?<![\w.])100\.(?:6[4-9]|[7-9]\d|1[01]\d|12[0-7])(?:\.\d{1,3}){2}(?![\w.])")),
    ("windows_home", re.compile(r"(?i)[a-z]:[\\/]+Users[\\/]+(?!alice\b|bob\b|someone\b|user\b|x\b|test\b|demo\b)[\w.-]+")),
    ("access_token", re.compile(r"\b(?:github_pat_|glpat-|gh[ousr]_|xox[baprs]-|hf_)[a-zA-Z0-9_-]{20,}")),
    ("telegram_token", re.compile(r"\b\d{8,10}:AA[A-Za-z0-9_-]{33}\b")),
    ("telegram_url", re.compile(r"https?://(?:api\.telegram\.org/bot\d{8,10}:[A-Za-z0-9_-]{30,}|t\.me/(?:\+|joinchat/)[A-Za-z0-9_-]{10,})", re.I)),
    ("discord_webhook", re.compile(r"https?://(?:ptb\.|canary\.)?discord(?:app)?\.com/api/webhooks/\d{17,20}/[A-Za-z0-9_-]{60,}", re.I)),
    ("discord_token", re.compile(r"\b[MN][A-Za-z\d]{23,27}\.[A-Za-z\d_-]{6}\.[A-Za-z\d_-]{27,38}\b")),
    ("slack_app_token", re.compile(r"\bxapp-1-[A-Za-z0-9-]{20,}\b")),
    ("x_bearer_token", re.compile(r"\bAAAAAAAAAAAAAAAAAAAAA[A-Za-z0-9%+/=-]{30,}")),
    ("notify_token", re.compile(r"\b(?:SCT\d+T[A-Za-z0-9]{20,}|syt_[A-Za-z0-9_]+_[A-Za-z0-9]{16,}_[A-Za-z0-9]{6})\b|https?://api\.day\.app/[A-Za-z0-9]{16,}/")),
    ("platform_token", re.compile(
        r"\b(?:"
        r"xai-[A-Za-z0-9_-]{32,}|gsk_[A-Za-z0-9]{40,}|pplx-[A-Za-z0-9]{40,}|r8_[A-Za-z0-9]{30,}|"
        r"cio[A-Za-z0-9]{32}|npm_[A-Za-z0-9]{36}|pypi-AgE[A-Za-z0-9_-]{50,}|dckr_pat_[A-Za-z0-9_-]{20,}|"
        r"sk_live_[A-Za-z0-9]{20,}|rk_live_[A-Za-z0-9]{20,}|whsec_[A-Za-z0-9]{24,}|"
        r"SG\.[A-Za-z0-9_-]{20,}\.[A-Za-z0-9_-]{40,}|re_[A-Za-z0-9]{24,}|"
        r"ntn_[A-Za-z0-9]{40,}|lin_api_[A-Za-z0-9]{40}|figd_[A-Za-z0-9_-]{40,}"
        r")\b"
    )),
    ("aws_temp_key", re.compile(r"\bASIA[0-9A-Z]{16}\b")),
    ("auth_header_secret", re.compile(
        r"Authorization:\s*(?:Bearer|Basic)\s+(?!<|\$|%|\{|xxx|test|demo|example|your[_-]|YOUR_|placeholder|REDACTED|\[REDACTED)[A-Za-z0-9._~+/=-]{24,}",
        re.I,
    )),
    ("minisign_secret", re.compile(r"minisign\s+encrypted\s+secret\s+key", re.I)),
    ("tunnel_domain", re.compile(
        r"(?<![A-Za-z0-9.-])(?!xxx\.|example(?:-[a-z0-9]+)?\.|demo(?:-[a-z0-9]+)?\.|test(?:-[a-z0-9]+)?\.)[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.(?:ts\.net|ngrok-free\.app|trycloudflare\.com)\b",
        re.I,
    )),
    ("cloud_key", re.compile(r"\b(?:AIza[0-9A-Za-z_-]{35}|LTAI[A-Za-z0-9]{16,})\b")),
    ("webhook_url", re.compile(
        r"https?://[^\s/\"']+(?:"
        r"/open-apis/bot/v2/hook/[A-Za-z0-9_-]{8,}|"
        r"/robot/send\?access_token=[A-Za-z0-9_-]{16,}|"
        r"/cgi-bin/webhook/send\?key=[A-Za-z0-9_-]{16,}|"
        r"/services/[A-Z0-9]{6,}/[A-Z0-9]{6,}/[A-Za-z0-9]{16,}"
        r")",
        re.I,
    )),
    ("jwt_token", re.compile(r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b")),
    ("conn_str_secret", re.compile(
        r"\b(?:postgres(?:ql)?|mysql|redis|rediss|mongodb(?:\+srv)?|amqp|amqps)://(?!\[REDACTED:)[^/\s:@]+:(?!\[REDACTED:)[^/\s@]+@",
        re.I,
    )),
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
benign_platform_tokens = (
    "SG." "abcdefghijklmnopqrst." "abcdefghijklmnopqrstuvwxyz0123456789abcd",
)
synthetic_uuid_re = re.compile(
    r"^(?:00000000|11111111|22222222|12345678|aaaaaaaa|bbbbbbbb|deadbeef)-",
    re.IGNORECASE,
)

extra_re = None
if extra_path.is_file():
    try:
        terms = [
            line.strip()
            for line in extra_path.read_text(encoding="utf-8", errors="ignore").splitlines()
            if line.strip() and not line.lstrip().startswith("#")
        ]
    except OSError:
        sys.exit("OSS audit BLOCKED: cannot read local extra ruleset.")
    if terms:
        try:
            extra_re = re.compile("(?:" + "|".join(terms) + ")", re.IGNORECASE)
        except re.error:
            sys.exit("OSS audit BLOCKED: invalid regex syntax in local extra ruleset.")

if require_extra and extra_re is None:
    sys.exit("OSS audit BLOCKED: OSS_AUDIT_REQUIRE_EXTRA=1 set but local extra ruleset is missing or empty.")

extra_note = " (+ private ruleset loaded)" if extra_re is not None else ""

managed_block_re = re.compile(r"<!--\s*SHUTONG:(?:RULES|SKILLS|INTEGRATION):START\b")
unofficial_mirror_re = re.compile(
    r"(?:registry\.npmmirror\.com|registry\.npm\.taobao\.org|rsproxy\.cn|mirrors\.tuna\.tsinghua\.edu\.cn|mirrors\.ustc\.edu\.cn)",
    re.I,
)

mode = sys.argv[3:]
if mode == ["--history"]:
    if git("branch", "--show-current").strip() != b"main":
        sys.exit("OSS release requires main. Never publish all refs.")
    strict_identities = os.environ.get("OSS_AUDIT_STRICT_IDENTITIES", "").strip() not in ("", "0", "false", "False")
    # Optional local allowlist: one SHA-256 digest of the exact Git "Name <email>"
    # per line, without the trailing newline. Never infer approval from HEAD or git config.
    # Loaded in both default mode (to exempt approved public maintainer identities from
    # private-ruleset false positives on commit metadata) and strict mode.
    identities = Path.home() / ".config/shutong/oss_audit_identities"
    approved = set()
    try:
        entries = identities.read_text(encoding="ascii").splitlines()
    except FileNotFoundError:
        entries = []  # Without a local allowlist, strict mode allows only noreply addresses.
    except (OSError, UnicodeError):
        sys.exit("OSS history BLOCKED: cannot read local identity allowlist.")
    for entry in entries:
        entry = entry.strip()
        if not entry or entry.startswith("#"):
            continue
        if not re.fullmatch(r"[a-fA-F0-9]{64}", entry):
            sys.exit("OSS history BLOCKED: invalid identity fingerprint in local allowlist.")
        approved.add(entry.lower())
    noreply = re.compile(rb"(?:noreply@github\.com|[^@\s]+@(?:users\.noreply\.github\.com|noreply\.[\w.-]+))", re.I)
    valid_email = re.compile(rb"^[^@\s]+@[^@\s]+$")
    fields = git("log", "-z", "--format=%an%x00%ae%x00%cn%x00%ce", "HEAD").split(b"\0")
    if fields.pop() or not fields or len(fields) % 4:
        sys.exit("OSS history BLOCKED: missing or malformed identities.")
    for name, email in zip(fields[::2], fields[1::2]):
        if not name.strip() or not valid_email.fullmatch(email):
            sys.exit("OSS history BLOCKED: missing or malformed identities.")
        identity = hashlib.sha256(name + b" <" + email + b">").hexdigest()
        if extra_re is not None and identity not in approved:
            ident_text = (name + b" <" + email + b">").decode("utf-8", errors="replace")
            if extra_re.search(ident_text):
                sys.exit("OSS history BLOCKED: blocked author or committer matched local ruleset.")
        if strict_identities and identity not in approved and not noreply.fullmatch(email):
            sys.exit("OSS history BLOCKED: unapproved author or committer in main history.")

    trailer_re = re.compile(
        r"^(?:Co-authored-by|Signed-off-by|Reviewed-by|Acked-by|Reported-by|Tested-by):\s+(.+<[^@\s]+@[^@\s]+>)\s*$",
        re.I,
    )
    msg_fields = git("log", "-z", "--format=%H%x00%B", "HEAD").split(b"\0")
    if msg_fields.pop() or not msg_fields or len(msg_fields) % 2:
        sys.exit("OSS history BLOCKED: missing or malformed commit messages.")
    msg_hits = []
    for sha_b, body_b in zip(msg_fields[::2], msg_fields[1::2]):
        sha = sha_b.decode("ascii", errors="replace")[:12]
        body = body_b.decode("utf-8", errors="replace")
        for line in body.splitlines():
            trailer_m = trailer_re.match(line)
            is_trailer = bool(trailer_m)
            trailer_approved = False
            if trailer_m:
                trailer_ident = trailer_m.group(1).strip().encode("utf-8")
                trailer_approved = hashlib.sha256(trailer_ident).hexdigest() in approved
            for rule_name, rx in generic_rules:
                if is_trailer and rule_name == "personal_email":
                    continue
                for m in rx.finditer(line):
                    val = m.group(0)
                    if rule_name == "api_secret" and val in benign_sk_prefixes:
                        continue
                    if rule_name == "real_uuid" and synthetic_uuid_re.match(val):
                        continue
                    msg_hits.append(f"{sha}: [{rule_name}]")
            if extra_re is not None and not trailer_approved and extra_re.search(line):
                msg_hits.append(f"{sha}: [extra]")
    if msg_hits:
        print(f"OSS history BLOCKED: {len(msg_hits)} commit message match(es) found:", file=sys.stderr)
        for h in msg_hits[:100]:
            print(" ", h, file=sys.stderr)
        sys.exit(1)

    print(f"OSS history identities and messages passed (main only){extra_note}.")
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

forbidden_parts = {".git", "data", "target", ".openidea", "backups", "dist", ".venv", ".venv313", "node_modules", ".tauri"}
forbidden_prefixes = (
    "desktop/src-tauri/binaries/",
    "desktop/src-tauri/gen/android/app/build/",
    "desktop/src-tauri/gen/android/.gradle/",
)
forbidden_names = {
    "team_rules.md", "frozen-manifest.json", "eval-trend.jsonl", "auth.json", "tokens.json",
}
forbidden_names_lower = {
    "oss_audit_identities", "oss_audit_extra.regex", "cli_token", "keystore.properties",
    "client.json", ".env", "model.lock", "local.properties",
    ".ds_store", "thumbs.db", ".npmrc", ".pypirc", ".netrc", ".git-credentials", "id_rsa", "id_ed25519",
}
forbidden_suffixes = {
    ".db", ".db-shm", ".db-wal", ".pem", ".key", ".p12", ".jks", ".keystore",
    ".log", ".apk", ".dmg", ".sig",
    ".p8", ".mobileprovision", ".sqlite", ".sqlite3", ".session", ".session-journal",
}
allowed_binary_suffixes = {".png", ".jpg", ".jpeg", ".webp", ".ico", ".icns"}
allowed_jar_paths = {"desktop/src-tauri/gen/android/gradle/wrapper/gradle-wrapper.jar"}
MAX_FILE_BYTES = 2 * 1024 * 1024

hits = []
if not mode:
    lic = root / "LICENSE"
    if not lic.is_file() or "Apache License" not in lic.read_text(encoding="utf-8", errors="ignore"):
        hits.append("LICENSE: [missing_license_file]")

for rel in paths:
    fpath = root / rel
    rel_parts = fpath.parts[len(root.parts):]
    if (fpath.is_symlink() or not fpath.is_file() or root not in fpath.resolve().parents
            or fpath.name.lower() in {"jdbc.properties", "clickhouse.properties", "redis.properties"}
            or any(part in forbidden_parts for part in rel_parts)
            or ("logs" in rel_parts and not rel.startswith("desktop/ui/src/features/logs/"))
            or rel.startswith(forbidden_prefixes)
            or rel.endswith(".cargo/credentials.toml")
            or (rel.startswith("corpus/") and rel not in {"corpus/README.md", "corpus/raw/.gitkeep", "corpus/parsed/.gitkeep"})
            or fpath.name in forbidden_names
            or fpath.name.lower() in forbidden_names_lower
            or fpath.name.lower().startswith(".env.")
            or fpath.suffix.lower() in forbidden_suffixes):
        hits.append(f"{rel}: [excluded or missing file]")
        continue
    raw = fpath.read_bytes()
    if len(raw) > MAX_FILE_BYTES:
        hits.append(f"{rel}: [oversized file > 2MiB]")
        continue
    if b"\x00" in raw[:4096]:
        ext = fpath.suffix.lower()
        if ext not in allowed_binary_suffixes and not (ext == ".jar" and rel in allowed_jar_paths):
            hits.append(f"{rel}: [unreviewed binary]")
        continue
    if fpath.suffix.lower() == ".jar" and rel not in allowed_jar_paths:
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
    if fpath.name == "Cargo.toml" and ("[package]" in text or "[workspace.package]" in text):
        if 'license = "Apache-2.0"' not in text and "license.workspace = true" not in text:
            hits.append(f"{rel}: [missing_apache_license]")
    for lineno, line in enumerate(text.splitlines(), 1):
        if is_lock and unofficial_mirror_re.search(line):
            hits.append(f"{rel}:{lineno}: [unofficial_mirror]")
        if is_md and managed_block_re.search(line):
            hits.append(f"{rel}:{lineno}: [managed_rules_block]")
        for rule_name, rx in generic_rules:
            if rule_name == "real_uuid" and (is_lock or is_svg):
                continue
            if is_lock and rule_name in {"discord_token", "platform_token"}:
                continue
            for m in rx.finditer(line):
                val = m.group(0)
                if rule_name == "private_ip" and (
                    (rel == "apps/kernel/src/alias.rs" and "url_guard(" in line and ".is_err()" in line)
                    or (rel == "apps/kernel/src/session_index.rs" and val == "192.168." + "1.42")
                ):
                    continue
                if rule_name == "conn_str_secret" and (
                    rel == "apps/kernel/src/ingest.rs" and "redact_secrets(" in line and ".example.com" in line
                ):
                    continue
                if rule_name == "platform_token" and rel == "apps/kernel/src/ingest.rs" and val in benign_platform_tokens:
                    continue
                if rule_name == "api_secret" and val in benign_sk_prefixes:
                    continue
                if rule_name == "real_uuid" and synthetic_uuid_re.match(val):
                    continue
                hits.append(f"{rel}:{lineno}: [{rule_name}]")
        if extra_re is not None and extra_re.search(line):
            hits.append(f"{rel}:{lineno}: [extra]")

if hits:
    print(f"OSS audit FAILED: {len(hits)} match(es) found:", file=sys.stderr)
    for h in hits[:100]:
        print(" ", h, file=sys.stderr)
    sys.exit(1)

print(f"OSS audit PASSED: scanned {len(paths)} files{extra_note}, 0 forbidden matches.")
PY
