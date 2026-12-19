# Shutong Web UI

React + TypeScript + Vite 前端工程，打包产物输出至 `dist/`（由 `apps/kernel/build.rs` 编译期嵌入 `st-kernel` 并挂载在 `/ui/`）。

## 常用命令

```bash
npm ci           # 安装依赖
npm run dev      # 本地开发调试
npm run build    # TypeScript 检查（tsc -b）与生产构建（dist/）
```
