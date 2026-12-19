#!/bin/bash
# Install a verified local App; never touch Application Support or disable Gatekeeper.
set -euo pipefail
source_app="${1:?用法: bash scripts/install_app.sh /路径/Shutong.app}"
[[ -d "$source_app/Contents/MacOS" ]] || { echo '不是 App bundle'; exit 1; }
bundle_id=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$source_app/Contents/Info.plist")
[[ "$bundle_id" == 'com.shutong.desktop' ]] || { echo 'bundle ID 不匹配'; exit 1; }
/usr/bin/codesign --verify --deep --strict "$source_app"
destination='/Applications/Shutong.app'
if /usr/bin/pgrep -f '^/Applications/Shutong.app/Contents/MacOS/' >/dev/null; then
  echo '请先从书童托盘选择退出，再运行安装。'; exit 1
fi
[[ -w /Applications ]] || { echo '没有 Applications 写权限，请在 Finder 拖入并完成系统授权。'; exit 1; }
stage=$(/usr/bin/mktemp -d /Applications/.shutong-install.XXXXXX)
/usr/bin/ditto "$source_app" "$stage/Shutong.app"
/usr/bin/codesign --verify --deep --strict "$stage/Shutong.app"
if [[ -e "$destination" ]]; then
  backup_dir=$(/usr/bin/mktemp -d /Applications/.shutong-backup.XXXXXX)
  /bin/mv "$destination" "$backup_dir/Shutong.app"
  echo "旧版本可从此处恢复：$backup_dir/Shutong.app"
fi
if ! /bin/mv "$stage/Shutong.app" "$destination"; then
  if [[ -n "${backup_dir:-}" ]]; then /bin/mv "$backup_dir/Shutong.app" "$destination"; fi
  exit 1
fi
/bin/rmdir "$stage"
# 备份轮换——只保留最近 2 份（本次+上一版），更早的自动清理。
# 限制本地备份数量，避免重复安装占满磁盘。
# macOS 系统 bash 3.2 无 mapfile，用 while-read 兼容写法。
olds=$(/bin/ls -dt /Applications/.shutong-backup.* 2>/dev/null | tail -n +3)
if [[ -n "$olds" ]]; then
  while IFS= read -r d; do rm -rf "$d"; done <<< "$olds"
  echo '已清理过期备份（保留最近 2 份）。'
fi
echo '安装完成。用户数据未改动；请从 Applications 打开书童。'
