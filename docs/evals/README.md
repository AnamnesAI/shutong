# 检索评测 Harness（`st-cli eval`）

`st-cli eval` 用于对本地运行中的 `st-kernel`（默认 `127.0.0.1:8431`）执行检索召回与诱饵防误触发（trap）评测，支持内嵌基础示例题集以及自定义外部 JSONL 题集。

## 文件说明

- `sample-evalset.jsonl` — 脱敏通用软件工程示例评测集（可作为自定义评测题集模板，也可通过 `--set` / `ST_EVAL_FILE` 加载自建语料对应的真实评测集）。

## 常用命令

```bash
# 运行基础评测（vector / bm25 / hybrid）并输出报告
st-cli eval

# 指定本地自建题集文件（JSONL 格式，每行含 id/question/keywords/type/decoy）
ST_EVAL_FILE="$HOME/evalset.jsonl" st-cli eval --set 150

# 按题型或参数验证（如时间窗口权重与诱饵剔除）
st-cli eval --kind temporal --top-n 5

# 导出题集模板
st-cli eval --export-questions
```

## 自定义题集 JSONL 字段

每行一条 JSON 记录：

- `id`：唯一题目编号（如 `Q001`）
- `question`：自然语言检索问句
- `keywords`：预期命中的文档标识符或关键词数组（gold 锚词）
- `decoy`（可选）：干扰文档标识符数组（用于检测相近版本或跨期文档误排在 gold 之前）
- `type`：题目分类（如 `decision`、`lesson`、`note`）
- `space`（可选）：目标空间 ID，留空则按默认检索策略

## 本地评测与快照

默认 `--set 50` 使用内嵌题集。`--set 150` 优先读取 `ST_EVAL_FILE`，未设置时使用随包示例。
登记预期命中文件会写回题集，须用仓库外的独立副本，并妥善保管备份与评测输出。

```bash
ST_EVAL_FILE="$HOME/evalset.jsonl" st-cli eval --set 150 --register-expected
```

`st-cli eval --frozen` 和 `scripts/rescan.sh` 读取本地 `docs/evals/frozen-manifest.json` 的最后一项。
示意结构如下。将路径、SHA-256 和同口径的实测基线替换成本机值。清单受 Git 忽略，快照应存放在仓库外。

```json
[{"name":"example","path":"/path/to/snapshot.db","sha256":"<sha256>","baseline":{"hybrid_t":{"trap":0}}}]
```

## 与 `scripts/release_check.sh` 配合

- `scripts/release_check.sh` 在检测到仓库内存在非空的 `docs/evals/MODEL.lock`（通过 `st-cli eval --lock-model` 生成，已被 `.gitignore` 忽略）或显式设置 `ST_REQUIRE_EVAL=1` 时，会严格执行第 3/4/8 步的检索评测、模型指纹校验与趋势门禁，并将结果追加到本地 `docs/eval-trend.jsonl`。
- 在未配置 `docs/evals/MODEL.lock` 的开源干净检出中，`scripts/release_check.sh` 会自动将第 3/4/8 步标记为 `SKIP` 并继续校验测试门、二进制泄漏门、OSS 审计与未推计数。
