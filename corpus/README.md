# 语料目录规范（inbox / parsed / raw）

> 原则：**目录格式与任何 RAG 方案无关**——哪天迁移 FastGPT/RAGFlow，把本目录原样喂进去即可。

## 流转

```
inbox/   新文档投放处（cron 自动写入或手动投放）—— ingest 只从这里读
parsed/  解析+切块后的统一 markdown（带 chunk 元数据，由 ingest 生成）
raw/     原始文档归档（PDF/DOCX 等原件保真）
```

## 文件命名

```
{YYYY-MM-DD}-{source}-{type}-{slug}.md
```

示例：
- `2026-09-03-codereview-dev-a1b2c3.md`（代码评审报告）
- `2026-08-26-import-retro-复盘归档.md`（外部导入的事故复盘）
- `2026-09-03-manual-weekly-周总结.md`（周期萃取知识总结）

## 元数据头（YAML frontmatter，必填）

```yaml
---
source: codereview      # 来源标识：codereview | import | manual | git | meeting
type: review            # review 评审报告/发现 | retro 事故复盘 | weekly 周萃取 | rule 业务规则 | design 设计文档 | meeting 会议纪要 | git 提交记录
date: 2026-09-03        # 内容产生的日期（非入库日期）
confidential: internal  # internal 内部(代码相关,本地embedding) | public 公开(可走API)
origin: ""              # 原始出处（工单号/URL/git SHA/团队会话等，可空）
---
```

正文为 markdown，不加其他要求（ingest 管道负责切块）。

## 约束

1. **inbox 只进不改**：入库后文件不修改、不删除（原文层是快照，修订通过新文件进入）
2. **敏感内容分级**：`confidential: internal` 的内容只走本地 Embedding，永不出机器
3. **单一职责**：本目录只存语料原文，索引存储在 `$ST_HOME/kernel.db`（SQLite），源码位于 `../apps/` 与 `../crates/`
