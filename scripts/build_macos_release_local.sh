#!/usr/bin/env bash
# Build and package Shutong macOS arm64 release artifacts locally with path
# remapping and binary leak checks, ready for local signing or cloud finalize-draft.
set -euo pipefail
umask 077

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
REPO_SLUG="${ST_GH_REPO:-AnamnesAI/shutong}"
OUT_DIR=""
SIGN_KEY=""
EXPECTED_TAG=""
UPLOAD_DRAFT_TAG=""
CHECK_ONLY=0

usage() {
  cat <<'EOF'
Usage: scripts/build_macos_release_local.sh [OPTIONS]

Options:
  --out-dir <dir>         Output directory for packaged macOS artifacts
                          (default: /tmp/shutong-macos-release-<version>)
  --sign-key <path>       Optional minisign private key path to sign .app.tar.gz locally
  --tag <vX.Y.Z>          Validate Cargo.toml and tauri.conf.json match <tag>
  --upload-draft <vX.Y.Z> Upload built macOS assets to an existing Draft GitHub Release
  --check-only            Verify version alignment, toolchain, and path-remap flags only
  -h, --help              Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --out-dir)
      OUT_DIR="${2:?Missing value for --out-dir}"
      shift 2
      ;;
    --sign-key)
      SIGN_KEY="${2:?Missing value for --sign-key}"
      shift 2
      ;;
    --tag)
      EXPECTED_TAG="${2:?Missing value for --tag}"
      shift 2
      ;;
    --upload-draft)
      UPLOAD_DRAFT_TAG="${2:?Missing value for --upload-draft}"
      shift 2
      ;;
    --check-only)
      CHECK_ONLY=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"

append_flag_if_missing() {
  local current="$1" flag="$2"
  case " $current " in
    *" $flag "*) printf '%s' "$current" ;;
    *)
      if [[ -n "$current" ]]; then
        printf '%s %s' "$current" "$flag"
      else
        printf '%s' "$flag"
      fi
      ;;
  esac
}

REMAP_RUST="--remap-path-prefix=${HOME}=/buildhome"
REMAP_C="-ffile-prefix-map=${HOME}=/buildhome"
export RUSTFLAGS="$(append_flag_if_missing "${RUSTFLAGS:-}" "$REMAP_RUST")"
export CFLAGS="$(append_flag_if_missing "${CFLAGS:-}" "$REMAP_C")"
export CXXFLAGS="$(append_flag_if_missing "${CXXFLAGS:-}" "$REMAP_C")"

VERSION="$(
  python3 - "$ROOT" "$EXPECTED_TAG" <<'PY'
import json
import re
import sys
from pathlib import Path

root = Path(sys.argv[1])
expected_tag = sys.argv[2].strip()

cargo_text = (root / "Cargo.toml").read_text(encoding="utf-8")
try:
    import tomllib  # type: ignore
    cargo_ver = tomllib.loads(cargo_text)["workspace"]["package"]["version"]
except ModuleNotFoundError:
    m = re.search(r'(?ms)^\[workspace\.package\].*?^version\s*=\s*"([^"]+)"', cargo_text)
    if not m:
        sys.exit("Failed to parse workspace.package.version from Cargo.toml")
    cargo_ver = m.group(1)

tauri_conf = json.loads((root / "desktop/src-tauri/tauri.conf.json").read_text(encoding="utf-8"))
tauri_ver = tauri_conf["version"]
if cargo_ver != tauri_ver:
    sys.exit(f"Version mismatch: Cargo.toml={cargo_ver} != tauri.conf.json={tauri_ver}")

if expected_tag:
    if not expected_tag.startswith("v"):
        sys.exit(f"Tag must start with 'v': {expected_tag}")
    if expected_tag[1:] != cargo_ver:
        sys.exit(f"Tag {expected_tag} does not match workspace version {cargo_ver}")

print(cargo_ver)
PY
)"

if [[ -z "$OUT_DIR" ]]; then
  OUT_DIR="/tmp/shutong-macos-release-${VERSION}"
fi

echo "=== Shutong macOS arm64 Release Build ==="
echo "Version:   $VERSION"
echo "Out dir:   $OUT_DIR"
echo "RUSTFLAGS: $RUSTFLAGS"
echo "CFLAGS:    $CFLAGS"

for tool in cargo rustc node npm cmake python3; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "Missing required tool in PATH: $tool" >&2
    exit 1
  fi
done

HAS_CARGO_TAURI=0
if command -v cargo-tauri >/dev/null 2>&1 || cargo tauri --version >/dev/null 2>&1; then
  HAS_CARGO_TAURI=1
fi

if [[ "$CHECK_ONLY" -eq 1 ]]; then
  if [[ "$HAS_CARGO_TAURI" -eq 0 ]]; then
    echo "WARN: cargo-tauri not found in PATH (required for full bundle build; install with 'cargo install tauri-cli@^2')"
  fi
  echo "CHECK_ONLY_OK version=$VERSION"
  exit 0
fi

if [[ "$HAS_CARGO_TAURI" -eq 0 ]]; then
  echo "Missing required tool in PATH: cargo-tauri (install with 'cargo install tauri-cli@^2')" >&2
  exit 1
fi

if [[ -n "$SIGN_KEY" && ! -f "$SIGN_KEY" ]]; then
  echo "Signing key file not found: $SIGN_KEY" >&2
  exit 1
fi

mkdir -p "$OUT_DIR"

echo "=== 1. Web UI check, build, and test ==="
(
  cd "$ROOT/desktop/ui"
  npm ci
  npx --no-install tsc -b
  npm run build
  npm test
)

echo "=== 2. Build release binaries & sidecars ==="
(
  cd "$ROOT"
  bash scripts/build_ui.sh
)

echo "=== 3. Verify zero-side-effect st-kernel --version ==="
PROBE_DIR="$(mktemp -d "$OUT_DIR/probe.XXXXXX")"
mkdir -p "$PROBE_DIR/home" "$PROBE_DIR/data"
KVER="$(
  cd "$PROBE_DIR"
  HOME="$PROBE_DIR/home" ST_HOME="$PROBE_DIR/data" ST_VAULT=0 ST_AUTH_MIRROR=0 \
    "$ROOT/target/release/st-kernel" --version
)"
echo "st-kernel --version: $KVER"
if [[ -n "$(ls -A "$PROBE_DIR/data")" ]]; then
  echo "st-kernel --version wrote unexpected files to ST_HOME" >&2
  exit 1
fi

echo "=== 4. Build Tauri macOS bundle (dmg + app) ==="
BUNDLE_DIR="$ROOT/desktop/src-tauri/target/release/bundle"
if [[ -d "$BUNDLE_DIR" ]]; then
  mv "$BUNDLE_DIR" "$OUT_DIR/prev-bundle.$$"
fi
TAURI_BUILD_RC=0
TAURI_LOG="$OUT_DIR/tauri-build.log"
(
  cd "$ROOT/desktop/src-tauri"
  cargo tauri build --ci --bundles dmg,app --config tauri.macos.conf.json -- --locked
) 2>&1 | tee "$TAURI_LOG" || TAURI_BUILD_RC=$?

echo "=== 5. Binary leak scan ==="
APP_BUNDLE="$BUNDLE_DIR/macos/Shutong.app"
if [[ ! -d "$APP_BUNDLE" ]]; then
  echo "Shutong.app bundle missing after cargo tauri build (exit=$TAURI_BUILD_RC)" >&2
  exit 1
fi
DMG_SRC="$(find "$BUNDLE_DIR/dmg" -maxdepth 1 -type f -name "*${VERSION}*.dmg" ! -name 'rw.*' 2>/dev/null | head -n 1 || true)"
if [[ "$TAURI_BUILD_RC" -ne 0 ]]; then
  if [[ -z "$DMG_SRC" || ! -f "$DMG_SRC" ]] && grep -qE 'bundle_dmg\.sh|-1712|AppleEvent|osascript' "$TAURI_LOG"; then
    ARCH="$(uname -m)"
    case "$ARCH" in
      arm64) DMG_ARCH="aarch64" ;;
      *) DMG_ARCH="$ARCH" ;;
    esac
    mkdir -p "$BUNDLE_DIR/dmg"
    DMG_STAGE="$(mktemp -d "$OUT_DIR/dmg-stage.XXXXXX")"
    cp -R "$APP_BUNDLE" "$DMG_STAGE/Shutong.app"
    ln -s /Applications "$DMG_STAGE/Applications"
    DMG_SRC="$BUNDLE_DIR/dmg/Shutong_${VERSION}_${DMG_ARCH}.dmg"
    if [[ -e "$DMG_SRC" || -L "$DMG_SRC" ]]; then
      mv "$DMG_SRC" "$OUT_DIR/prev-dmg.$$.dmg"
    fi
    DISKUTIL_HELP=""
    if command -v diskutil >/dev/null 2>&1; then
      DISKUTIL_HELP="$(diskutil image create from --help 2>/dev/null || true)"
    fi
    if [[ "$DISKUTIL_HELP" == *"diskutil image create from"* && "$DISKUTIL_HELP" == *"--volumeName"* ]]; then
      echo "WARN: cargo tauri dmg bundler failed in headless session (exit=$TAURI_BUILD_RC). Falling back to diskutil image create from."
      diskutil image create from --format UDZO --volumeName "Shutong" "$DMG_STAGE" "$DMG_SRC"
    else
      echo "WARN: cargo tauri dmg bundler failed in headless session (exit=$TAURI_BUILD_RC). Falling back to hdiutil create."
      hdiutil create -volname "Shutong" -srcfolder "$DMG_STAGE" -ov -format UDZO "$DMG_SRC"
    fi
  else
    echo "cargo tauri build failed (exit=$TAURI_BUILD_RC); see $TAURI_LOG" >&2
    exit "$TAURI_BUILD_RC"
  fi
fi
if [[ -z "$DMG_SRC" || ! -f "$DMG_SRC" ]]; then
  echo "Expected DMG for version $VERSION not found under $BUNDLE_DIR/dmg" >&2
  exit 1
fi

LEAK_FILES=(
  "$APP_BUNDLE/Contents/MacOS/app"
  "$APP_BUNDLE/Contents/MacOS/st-kernel"
  "$APP_BUNDLE/Contents/MacOS/st-cli"
  "$APP_BUNDLE/Contents/MacOS/st-mcp"
  "$ROOT/target/release/st-kernel"
  "$ROOT/target/release/st-cli"
  "$ROOT/target/release/st-mcp"
)
PATTERN='sk-[A-Za-z0-9-]{16,}|ghp_[A-Za-z0-9]{20,}|AKIA[A-Z0-9]{12,}'
FILTER='[0-9]|ghp_|AKIA'
if [[ -n "${USER:-}" ]]; then
  PATTERN="${PATTERN}|${USER}"
  FILTER="${FILTER}|${USER}"
fi
LEAK_COUNT="$(strings -a "${LEAK_FILES[@]}" 2>/dev/null | grep -oE "$PATTERN" | grep -cE "$FILTER" || true)"
if [[ "${LEAK_COUNT:-0}" -ne 0 ]]; then
  echo "Binary leak scan failed: $LEAK_COUNT matches found" >&2
  exit 1
fi
echo "Binary leak scan PASSED (0 matches)"

echo "=== 6. Package 4 macOS artifacts ==="
cp "$DMG_SRC" "$OUT_DIR/Shutong_${VERSION}_aarch64.dmg"
COPYFILE_DISABLE=1 tar czf "$OUT_DIR/Shutong_${VERSION}_aarch64.app.tar.gz" \
  -C "$BUNDLE_DIR/macos" Shutong.app

python3 -B "$ROOT/scripts/release_manifest.py" inspect-app-tar \
  --archive "$OUT_DIR/Shutong_${VERSION}_aarch64.app.tar.gz"

STAGE_FULL="$(mktemp -d "$OUT_DIR/stage-full.XXXXXX")"
cp "$ROOT/target/release/st-kernel" "$ROOT/target/release/st-cli" "$ROOT/target/release/st-mcp" "$ROOT/LICENSE" "$STAGE_FULL/"
chmod +x "$STAGE_FULL/st-kernel" "$STAGE_FULL/st-cli" "$STAGE_FULL/st-mcp"
COPYFILE_DISABLE=1 tar czf "$OUT_DIR/shutong-macos-arm64-v${VERSION}.tar.gz" \
  -C "$STAGE_FULL" st-kernel st-cli st-mcp LICENSE

STAGE_CLI="$(mktemp -d "$OUT_DIR/stage-cli.XXXXXX")"
cp "$ROOT/target/release/st-cli" "$ROOT/target/release/st-mcp" "$ROOT/LICENSE" "$STAGE_CLI/"
cp "$ROOT/scripts/cli-setup.sh" "$STAGE_CLI/setup.sh"
chmod +x "$STAGE_CLI/st-cli" "$STAGE_CLI/st-mcp" "$STAGE_CLI/setup.sh"
COPYFILE_DISABLE=1 tar czf "$OUT_DIR/shutong-cli-macos-arm64-v${VERSION}.tar.gz" \
  -C "$STAGE_CLI" st-cli st-mcp setup.sh LICENSE

UPLOAD_ASSETS=(
  "$OUT_DIR/Shutong_${VERSION}_aarch64.dmg"
  "$OUT_DIR/Shutong_${VERSION}_aarch64.app.tar.gz"
  "$OUT_DIR/shutong-macos-arm64-v${VERSION}.tar.gz"
  "$OUT_DIR/shutong-cli-macos-arm64-v${VERSION}.tar.gz"
)

if [[ -n "$SIGN_KEY" ]]; then
  echo "=== 7. Sign updater archive locally ==="
  TAURI_SIGNING_PRIVATE_KEY_PASSWORD="${TAURI_SIGNING_PRIVATE_KEY_PASSWORD:-}" \
    cargo tauri signer sign -f "$SIGN_KEY" -p "${TAURI_SIGNING_PRIVATE_KEY_PASSWORD:-}" \
    --app-version "$VERSION" "$OUT_DIR/Shutong_${VERSION}_aarch64.app.tar.gz"
  python3 -B "$ROOT/scripts/release_manifest.py" verify-sig-metadata \
    --tauri-conf "$ROOT/desktop/src-tauri/tauri.conf.json" \
    --sig-file "$OUT_DIR/Shutong_${VERSION}_aarch64.app.tar.gz.sig" \
    --expected-version "$VERSION"
  UPLOAD_ASSETS+=("$OUT_DIR/Shutong_${VERSION}_aarch64.app.tar.gz.sig")
fi

if [[ -n "$UPLOAD_DRAFT_TAG" ]]; then
  echo "=== 8. Upload assets to Draft Release $UPLOAD_DRAFT_TAG ==="
  IS_DRAFT="$(gh release view "$UPLOAD_DRAFT_TAG" --repo "$REPO_SLUG" --json isDraft --jq '.isDraft')"
  if [[ "$IS_DRAFT" != "true" ]]; then
    echo "Refusing upload: release $UPLOAD_DRAFT_TAG is not a draft (isDraft=$IS_DRAFT)" >&2
    exit 1
  fi
  for asset in "${UPLOAD_ASSETS[@]}"; do
    echo "Uploading $(basename "$asset")..."
    gh release upload "$UPLOAD_DRAFT_TAG" "$asset" --repo "$REPO_SLUG" --clobber
  done
fi

ls -lh "${UPLOAD_ASSETS[@]}"
echo ""
echo "MACOS_LOCAL_BUILD_OK version=$VERSION out_dir=$OUT_DIR"
echo "Next steps (hybrid release):"
echo "  1. Ensure Draft Release v${VERSION} has Linux + macOS assets:"
echo "     gh release upload v${VERSION} ${OUT_DIR}/Shutong_${VERSION}_aarch64.* ${OUT_DIR}/shutong-*-macos-arm64-v${VERSION}.tar.gz --repo ${REPO_SLUG} --clobber"
echo "  2. Run cloud finalize-draft (signs if .sig absent, verifies minisign, generates latest.json & SHA256SUMS.txt):"
echo "     gh workflow run release.yml --repo ${REPO_SLUG} -f tag=v${VERSION} -f mode=finalize-draft"
