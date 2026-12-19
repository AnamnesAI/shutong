# 书童 · 记忆亮点

此方案取代早期墨绿「书」字印章方向。保留已确认的开放环与记忆圆点，使用精确矢量曲线、圆端头和纯色；圆点的细蓝边改善浅色背景下的辨识度。无字体、渐变、阴影或栅格描摹杂边。

- 蓝环：`#345CFF`，持续积累的记忆。
- 亮点：`#DFFF63`，被唤回的信息。
- App 满幅底色：`#F7F8FC`。
- 唯一造型源：`mark.svg`。图形安全边距大于画布的 16%。
- `icon-master.svg` / `icon-master.png`：1024 × 1024 直角满幅母图。
- `icon-macos.svg` / `icon-macos.png`：1024 × 1024 macOS 专用母图，圆角底板外部透明；`icon.icns` 从这一版生成。
- `macos-icon-preview.png`：macOS 圆角图标在浅色、深色背景及小尺寸下的预览。
- `brand-preview.png`：大图、浅色/深色品牌组合与 16–64px 原尺寸预览（展示示意，非 App 截图）。

## 生成

安装 Python Pillow 与 Node.js sharp 后，在仓库根目录运行：

```sh
python3 scripts/generate_brand_icons.py
```

可用 `NODE_PATH` 指向已有的 Node.js 依赖目录。macOS 使用系统 `iconutil` 生成含 16px / Retina 的 ICNS；其他系统使用 Pillow 的多尺寸 ICNS 编码器。生成脚本原地更新 16 个平台图标及 `desktop/ui/public/favicon.svg`。平台 PNG 使用不透明 RGBA 与 sRGB 配置；ICO 包含 16/24/32/48/64/128/256px。

网页 favicon 与两处品牌图共用同一份透明 SVG，以紧凑 viewBox 提高小尺寸可见性。App 母图保留平台裁切安全区。两者使用完全相同的造型和颜色。

## macOS App 图标外轮廓

采用圆角方形底板，1024px 画布中底板为 824px、四周透明边距为 100px，内部标志等比缩至 82%，保持原有颜色与造型。传统 ICNS 在 macOS 15 上显式提供圆角轮廓，不能假定系统会替满幅方图裁圆角。新版系统的图标自动处理不应作为旧版 ICNS 的保证。

仅生成这一版：`python3 scripts/generate_brand_icons.py --macos-only`。该命令只更新 `icon.icns` 与 macOS 母图/预览，不改 Windows/Linux 图标、favicon 或托盘模板。

主 App 使用 `/ui/favicon.svg`；远程页使用 `/remote/favicon.svg`，由现有路由读取同一构建产物。旁边已有「书童」文字，图片用空 alt 避免屏幕阅读器重复播报。

## macOS 菜单栏托盘

`desktop/src-tauri/icons/tray-template.png` 是独立的 36×36px 透明底黑色模板（18pt @2x），从同一个 `mark.svg` 派生。它在原有 16 个 App 图标之外单独提供，由 `tauri::include_image!` 编译期嵌入。macOS 使用 `icon_as_template(true)` 按 alpha 通道着色，以适应浅色/深色菜单栏；其他平台继续使用彩色 App 图标。

托盘不可复用不透明满幅母图，否则模板会变成实心方块。仅重新生成托盘时运行 `python3 scripts/generate_brand_icons.py --tray-only`。

## 发布

重新构建 UI、嵌入 UI 的内核和 Tauri App 后即会带入新图标；若安装后 macOS Dock 仍显示旧图标，可执行 `killall Dock` 刷新。

历史 `*-concept.png`、`*-prompt.md` 和早期 `logo-design-spec.md` 仅记录设计过程；以本文件与 `mark.svg` 为现行标准。
