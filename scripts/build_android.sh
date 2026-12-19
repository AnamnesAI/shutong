#!/bin/bash
# 书童 Android WebView 壳：默认构建可侧载的 arm64 debug APK。
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
export JAVA_HOME="${JAVA_HOME:-/opt/homebrew/opt/openjdk@17/libexec/openjdk.jdk/Contents/Home}"
export ANDROID_HOME="${ANDROID_HOME:-$HOME/Library/Android/sdk}"
export NDK_HOME="${NDK_HOME:-$ANDROID_HOME/ndk/27.0.12077973}"

test -x "$JAVA_HOME/bin/java" || { echo "缺少 Java 17: $JAVA_HOME" >&2; exit 1; }
test -d "$NDK_HOME" || { echo "缺少 Android NDK: $NDK_HOME" >&2; exit 1; }

cd "$ROOT/desktop/ui"
npm run build

cd "$ROOT/desktop/src-tauri"
cargo-tauri android build --debug --apk --target aarch64 --ci

SOURCE="$ROOT/desktop/src-tauri/gen/android/app/build/outputs/apk/universal/debug/app-universal-debug.apk"
VERSION="$(python3 -c "import json; print(json.load(open('$ROOT/desktop/src-tauri/tauri.conf.json'))['version'])")"
OUTPUT="$ROOT/dist/android/shutong-android-v${VERSION}-arm64-debug.apk"
mkdir -p "$(dirname "$OUTPUT")"
cp "$SOURCE" "$OUTPUT"
shasum -a 256 "$OUTPUT"
echo "APK: $OUTPUT"
