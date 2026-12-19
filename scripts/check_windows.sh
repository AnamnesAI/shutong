#!/bin/bash
# ============================================================================
# scripts/check_windows.sh —— ：Windows 交叉编译验证门（可重复执行）。
#
# 目标：在 macOS 宿主上经 cargo-xwin 完成 x86_64-pc-windows-msvc 全量编译验证：
# [自检] 环境五项（rustup target / cargo-xwin / ninja / lld-link wrapper /
# 中毒 CMakeCache）→ [check] cargo xwin check --all-targets（含测试目标）
# → [build] cargo xwin build --release（产出 .exe）
#
# 用法：
# scripts/check_windows.sh # 自检 + check --all-targets + release build
# scripts/check_windows.sh --skip-build # 只跑自检 + check（快速回路，不产 .exe）
# scripts/check_windows.sh --clean-llama # 先清 llama-cpp-sys-2 构建缓存再跑全流程
# # （P2 实测：CMakeCache 中毒/换环境后重试必清，
# # 否则 cmake 复用旧绝对路径缓存反复失败）
# scripts/check_windows.sh --clean-all # 先清整个 windows target 目录再跑全流程
# # （磁盘回收复用：release 全量 +3~8GB）
# scripts/check_windows.sh --fix-env # lld-link wrapper 缺失/失健时自动重建
# # （rust-lld 的 @rpath/libLLVM.dylib dyld 坑，
# # wrapper 显式 DYLD_LIBRARY_PATH 指到工具链 lib）
#
# 退出码：0 全绿；1 自检失败；2 check 失败；3 build 失败。
#
# 构建环境注意事项：
# 1. ninja 必须位于 cargo-xwin 缓存目录（~/Library/Caches/cargo-xwin/）——cmake
# 工具链经 CMAKE_MAKE_PROGRAM 找它；装系统 ninja 也行但 xwin 缓存版随 SDK 生命周期。
# 2. lld-link 必须是 wrapper 脚本而非直指 rust-lld 的软链：rustup 的 rust-lld 以
# @rpath/libLLVM.dylib 解析到构建树路径（本机不存在）→ dyld 加载失败。wrapper
# 用 exec -a lld-link 保持 argv[0] 使 lld 正确分派 COFF link flavor。
# 3. llama-cpp-sys-2 构建失败重试前必清 target/x86_64-pc-windows-msvc/*/build/
# llama-cpp-sys-2-*（连 .fingerprint 同名条目一起清，否则指纹判新跳过重建）。
# ============================================================================
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CALL_PWD="$(pwd)"
if [[ -n "${CARGO_TARGET_DIR:-}" ]]; then
  case "$CARGO_TARGET_DIR" in
    /*) TARGET_DIR="$CARGO_TARGET_DIR" ;;
    *) TARGET_DIR="$CALL_PWD/$CARGO_TARGET_DIR" ;;
  esac
else
  TARGET_DIR="$REPO_ROOT/target"
fi
export CARGO_TARGET_DIR="$TARGET_DIR"
TARGET_TRIPLE="x86_64-pc-windows-msvc"
WIN_TARGET_DIR="$TARGET_DIR/$TARGET_TRIPLE"

# cargo-xwin 缓存目录（ninja/lld-link/clang-cl/cmake 工具链所在；Linux 宿主为 ~/.cache）
case "$(uname -s)" in
  Darwin) XWIN_CACHE="${XWIN_CACHE_DIR:-$HOME/Library/Caches/cargo-xwin}" ;;
  *)      XWIN_CACHE="${XWIN_CACHE_DIR:-$HOME/.cache/cargo-xwin}" ;;
esac

SKIP_BUILD=0 CLEAN_LLAMA=0 CLEAN_ALL=0 FIX_ENV=0
for arg in "$@"; do
  case "$arg" in
    --skip-build)  SKIP_BUILD=1 ;;
    --clean-llama) CLEAN_LLAMA=1 ;;
    --clean-all)   CLEAN_ALL=1 ;;
    --fix-env)     FIX_ENV=1 ;;
    -h|--help)     sed -n '3,32p' "$0"; exit 0 ;;
    *) echo "未知参数：${arg}（--help 看用法）"; exit 1 ;;
  esac
done

step()  { printf '\n[check_windows] %s\n' "$*"; }
ok()    { printf '  ✅ %s\n' "$*"; }
warn()  { printf '  ⚠️  %s\n' "$*"; }
fail()  { printf '  ⛔ %s\n' "$*"; }

# ---------------------------------------------------------------------------
step "第 1 段·环境自检（五项）"
ENV_FAIL=0

# 1a. rustup target
if rustup target list --installed 2>/dev/null | grep -qx "$TARGET_TRIPLE"; then
  ok "rustup target $TARGET_TRIPLE 已安装"
else
  fail "rustup target $TARGET_TRIPLE 未安装"
  echo "     修复：rustup target add $TARGET_TRIPLE"
  ENV_FAIL=1
fi

# 1b. cargo-xwin
if cargo xwin --version >/dev/null 2>&1; then
  ok "cargo-xwin $(cargo xwin --version 2>/dev/null | head -1)"
else
  fail "cargo-xwin 不可用"
  echo "     修复：cargo install cargo-xwin"
  ENV_FAIL=1
fi

# 1c. ninja（须在 xwin 缓存目录）
if [[ -x "$XWIN_CACHE/ninja" ]] && "$XWIN_CACHE/ninja" --version >/dev/null 2>&1; then
  ok "ninja $("$XWIN_CACHE/ninja" --version 2>/dev/null) @ $XWIN_CACHE"
else
  fail "ninja 缺失或不可执行（$XWIN_CACHE/ninja）"
  echo "     修复：从 https://github.com/ninja-build/ninja/releases 下载对应平台二进制"
  echo "          放入 $XWIN_CACHE/ 并 chmod +x（llama-cpp-sys-2 的 cmake Ninja 生成器依赖它）"
  ENV_FAIL=1
fi

# 1d. lld-link wrapper 健康度：存在 + 是脚本（非软链）+ 能真跑出 LLD 版本
lld_healthy=0
if [[ -f "$XWIN_CACHE/lld-link" && -x "$XWIN_CACHE/lld-link" ]]; then
  if head -1 "$XWIN_CACHE/lld-link" | grep -q '^#!'; then
    if "$XWIN_CACHE/lld-link" --version 2>/dev/null | grep -q 'LLD'; then
      ok "lld-link wrapper 健康（$("$XWIN_CACHE/lld-link" --version 2>/dev/null | head -1)）"
      lld_healthy=1
    else
      warn "lld-link 存在但 --version 无 LLD 输出（dyld rpath 坑疑似复发）"
    fi
  else
    warn "lld-link 不是 wrapper 脚本（可能是坏软链/裸二进制，dyld rpath 坑高发形态）"
  fi
else
  warn "lld-link wrapper 缺失（$XWIN_CACHE/lld-link）"
fi
if [[ $lld_healthy -eq 0 ]]; then
  if [[ $FIX_ENV -eq 1 ]]; then
    step "  --fix-env：重建 lld-link wrapper"
    SYSROOT="$(rustc --print sysroot 2>/dev/null)"
    RUST_LLD="$SYSROOT/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin/rust-lld"
    if [[ -n "$SYSROOT" && -x "$RUST_LLD" ]]; then
      mkdir -p "$XWIN_CACHE"
      cat > "$XWIN_CACHE/lld-link" <<EOF
#!/bin/bash
# cargo-xwin lld-link wrapper（由 check_windows.sh --fix-env 生成）：
# rustup 的 rust-lld 以 @rpath/libLLVM.dylib 解析到构建树路径（本机不存在）→ dyld 失败。
# 显式 DYLD_LIBRARY_PATH 指到工具链 lib（libLLVM.dylib 实际所在）；
# exec -a 保持 argv[0]=lld-link 使 lld 正确分派 COFF link flavor。
DYLD_LIBRARY_PATH="$SYSROOT/lib\${DYLD_LIBRARY_PATH:+:\$DYLD_LIBRARY_PATH}" \\
exec -a lld-link "$RUST_LLD" "\$@"
EOF
      chmod +x "$XWIN_CACHE/lld-link"
      if "$XWIN_CACHE/lld-link" --version 2>/dev/null | grep -q 'LLD'; then
        ok "lld-link wrapper 重建成功"
      else
        fail "wrapper 重建后仍不健康（rust-lld 路径：${RUST_LLD}）"
        ENV_FAIL=1
      fi
    else
      fail "找不到 rust-lld（sysroot=${SYSROOT}）"
      ENV_FAIL=1
    fi
  else
    fail "lld-link wrapper 不健康（重跑加 --fix-env 可自动重建）"
    ENV_FAIL=1
  fi
fi

# 1e. 中毒 CMakeCache 检测（健康签名：clang-cl 编译器 + xwin 缓存 ninja；
# 其余形态（如 /usr/bin/cc 残留）= 中毒，cmake 复用旧绝对路径会反复失败）
step "  检查 llama-cpp-sys-2 CMakeCache 中毒签名"
poisoned=()
while IFS= read -r cache; do
  cc="$(grep -m1 '^CMAKE_C_COMPILER:STRING=' "$cache" 2>/dev/null | cut -d= -f2-)"
  if [[ "$cc" != *clang-cl* ]]; then
    poisoned+=("$(dirname "$(dirname "$(dirname "$cache")")")")
  fi
done < <(find "$WIN_TARGET_DIR" -path '*llama-cpp-sys-2-*/out/build/CMakeCache.txt' 2>/dev/null)
if [[ ${#poisoned[@]} -eq 0 ]]; then
  ok "无中毒 CMakeCache（或尚无 llama 构建缓存）"
else
  warn "发现中毒 CMakeCache ${#poisoned[@]} 处（编译器非 clang-cl 的旧缓存），自动清理："
  for d in "${poisoned[@]}"; do
    echo "     rm -rf $d"
    rm -rf "$d"
    # 同名 .fingerprint 一并清，防指纹判新跳过重建
    rm -rf "$WIN_TARGET_DIR/release/.fingerprint/$(basename "$d")" \
           "$WIN_TARGET_DIR/debug/.fingerprint/$(basename "$d")" 2>/dev/null
  done
fi

# 显式清理旗标
if [[ $CLEAN_ALL -eq 1 ]]; then
  step "  --clean-all：清整个 $WIN_TARGET_DIR"
  rm -rf "$WIN_TARGET_DIR"
  ok "已清（release 全量重编预计 +3~8GB 磁盘、10+ 分钟）"
elif [[ $CLEAN_LLAMA -eq 1 ]]; then
  step "  --clean-llama：清 llama-cpp-sys-2 构建缓存"
  n=0
  for d in "$WIN_TARGET_DIR"/*/build/llama-cpp-sys-2-*; do
    [[ -d "$d" ]] || continue
    echo "     rm -rf $d"; rm -rf "$d"; n=$((n+1))
    rm -rf "$WIN_TARGET_DIR/release/.fingerprint/$(basename "$d")" \
           "$WIN_TARGET_DIR/debug/.fingerprint/$(basename "$d")" 2>/dev/null
  done
  ok "已清 $n 处 llama 构建目录（C++ 全量重编）"
fi

# 附加：磁盘余量（release 全量 +3~8GB；不足时提示先清 debug）
# df -g 是 BSD/macOS 专属 flag（Linux 宿主 busybox/coreutils df 无 -g 直接
# 报错，free_gb 落空余量检查静默失效）→ df -Pk（POSIX 标准，1K 块）+ awk 换算 GB，
# macOS/Linux 宿主同构可用。
free_gb=$(df -Pk "$(dirname "$WIN_TARGET_DIR")" 2>/dev/null | awk 'NR==2{print int($4/1024/1024)}')
if [[ -n "$free_gb" && "$free_gb" -lt 10 ]]; then
  warn "磁盘余量 ${free_gb}GB（<10GB）：建议先 scripts/check_windows.sh --clean-all 或"
  echo "     手动清 $WIN_TARGET_DIR/debug 再跑 release build"
fi

if [[ $ENV_FAIL -ne 0 ]]; then
  fail "环境自检未过——先按上方修复提示补齐环境"
  exit 1
fi
ok "环境自检五项通过"

# ---------------------------------------------------------------------------
step "第 2 段·cargo xwin check --all-targets（含测试目标）"
cd "$REPO_ROOT" || { fail "仓库根目录不存在"; exit 1; }
if cargo xwin check --workspace --target "$TARGET_TRIPLE" --all-targets; then
  ok "Windows check --all-targets 零错误"
else
  fail "Windows check 失败（exit $?)"
  echo "     若为 llama-cpp-sys-2 C++ 构建失败：重试前先跑 scripts/check_windows.sh --clean-llama"
  exit 2
fi

# ---------------------------------------------------------------------------
if [[ $SKIP_BUILD -eq 1 ]]; then
  step "第 3 段·release build（--skip-build 跳过）"
  printf '  ✅ 按请求跳过（快速回路：自检+check 已过）\n'
  exit 0
fi

step "第 3 段·cargo xwin build --release（产出 .exe）"
if cargo xwin build --workspace --target "$TARGET_TRIPLE" --release; then
  ok "Windows release build 成功"
else
  fail "Windows release build 失败（exit $?）"
  echo "     若为 llama-cpp-sys-2 C++ 构建失败：重试前先跑 scripts/check_windows.sh --clean-llama"
  exit 3
fi

step "产物清单（$WIN_TARGET_DIR/release/*.exe）"
exe_count=0
for f in "$WIN_TARGET_DIR"/release/*.exe; do
  [[ -f "$f" ]] || continue
  printf '  ✅ %-12s %s\n' "$(basename "$f")" "$(du -h "$f" | cut -f1)  $f"
  exe_count=$((exe_count+1))
done
if [[ $exe_count -eq 0 ]]; then
  fail "未找到 .exe 产物"
  exit 3
fi
printf '\n[check_windows] 全流程通过：自检 5 项 ✅ + check --all-targets ✅ + release %d 个 .exe ✅\n' "$exe_count"
exit 0
