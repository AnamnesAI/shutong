#!/usr/bin/env bash
# Export only the reviewed main tree. Never include local refs, remotes or ignored data.
set -euo pipefail
umask 077
SRC="$(cd "$(dirname "$0")/.." && pwd)"
DEST="${1:-/tmp/shutong-oss}"
cd "$SRC"
[ "$(git branch --show-current)" = main ] || { echo "Only main can be exported" >&2; exit 1; }
[ -z "$(git status --porcelain --untracked-files=no)" ] || { echo "Tracked changes differ from HEAD" >&2; exit 1; }
REV="$(git rev-parse --verify HEAD)"
mkdir -m 700 "$DEST"
git archive "$REV" | tar -x -C "$DEST"
bash "$SRC/scripts/oss_audit.sh" --tree "$DEST"
echo "Source-only candidate verified. Git history is excluded. Check --history before publishing Git."
