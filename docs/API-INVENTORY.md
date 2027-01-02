# HTTP API 接口清单

> 本文档由 `scripts/gen_api_inventory.py` 自动从 `apps/kernel/src/lib.rs` 路由表与 `crates/shutong-client/src/mcp_tools.rs` 提取生成。

- **`.route(...)` 注册数**：**296**
- **方法 × 路径总行数**：**313**（同一路径支持多个 HTTP 方法时分列）
- **MCP 工具映射数**：**53**（详见文末 MCP 映射表与 [MCP-RUST-DESIGN.md](MCP-RUST-DESIGN.md)）
- **默认监听地址**：`http://127.0.0.1:8431`（可通过 `ST_KERNEL_PORT` / `ST_KERNEL_BIND` 覆盖）
- **鉴权策略**：除前端静态壳（`/ui/*`）、登录初始化入口（`/api/auth/status`、`/api/auth/init`、`/api/auth/login`）、一次性配对兑换、`/updater/*` 与本地 `/docs` 外，全部接口默认校验 `x-shutong-key` / 会话凭据。

## 检索、上下文与核查（16）

| 方法 | 路径 | 处理函数 | 已知消费方 |
|---|---|---|---|
| `POST` | `/api/search` | `search_api` | UI + MCP + CLI |
| `GET` | `/api/v2/index/status` | `index_status_api` | UI |
| `POST` | `/api/v2/index/optimize` | `index_optimize_api` | UI |
| `GET` | `/api/v2/index/checkup` | `index_checkup_api` | UI |
| `GET` | `/api/v2/search/suggest` | `search_suggest_api` | 内部/预留 |
| `GET` | `/api/v2/fs` | `fs_api` | UI + MCP |
| `POST` | `/api/v2/fs` | `fs_write_api` | UI + MCP |
| `POST` | `/api/v2/search` | `search_v2_api` | 内部/预留 |
| `GET` | `/api/v2/tree` | `tree_api` | UI |
| `POST` | `/api/claims_check` | `claims_check_api` | MCP + CLI |
| `POST` | `/api/claims_check/start` | `claims_check_start_api` | 内部/预留 |
| `GET` | `/api/claims_check/task` | `claims_check_task_api` | 内部/预留 |
| `GET` | `/api/v2/context/bundle` | `context_bundle_api` | UI + MCP + CLI |
| `POST` | `/api/v2/context/pack` | `context_pack_api` | UI + MCP |
| `POST` | `/api/v2/impact/scan` | `impact_scan_api` | MCP |
| `GET` | `/api/recall_evidence` | `recall_evidence_api` | MCP + CLI |

## 记忆、规则与审裁（48）

| 方法 | 路径 | 处理函数 | 已知消费方 |
|---|---|---|---|
| `GET` | `/api/memories` | `memories_list` | UI + MCP |
| `GET` | `/api/v2/automations/{id}/schedule/preview` | `automation_schedule_preview_api` | UI |
| `GET` | `/api/v2/memories/asof` | `memories_asof_api` | UI |
| `GET` | `/api/v2/review/feed` | `review_feed_api` | UI |
| `POST` | `/api/v2/review/act` | `review_act_api` | UI + MCP |
| `GET` | `/api/v2/review/duplicate_clusters` | `review_duplicate_clusters_api` | UI |
| `POST` | `/api/v2/review/duplicate_clusters/act` | `review_duplicate_cluster_act_api` | UI |
| `GET` | `/api/v2/review/unverified` | `review_unverified_api` | UI |
| `POST` | `/api/v2/review/confirm_batch` | `review_confirm_batch_api` | UI |
| `POST` | `/api/v2/thread-messages/distill/preview` | `thread_distill_preview_api` | UI |
| `GET` | `/api/v2/sources/{file}/extract/preview` | `source_extract_preview_api` | UI |
| `POST` | `/api/extract_memories` | `extract_memories_api` | MCP + CLI |
| `GET` | `/api/restore/preview` | `restore_preview_api` | UI |
| `GET` | `/api/v2/rules` | `rules_api` | UI |
| `POST` | `/api/v2/rules` | `rules_post` | UI |
| `POST` | `/api/v2/rules/propose-auto` | `rules_propose_auto_api` | UI |
| `POST` | `/api/v2/rules/act` | `rules_act_api` | UI |
| `POST` | `/api/v2/rules/{id}/outcome` | `rule_outcome_api` | UI |
| `GET` | `/api/flags` | `flags_api` | UI + MCP + CLI |
| `POST` | `/api/flag_resolve` | `flag_resolve_api` | MCP + CLI |
| `GET` | `/api/follow_ups` | `follow_ups_api` | MCP |
| `POST` | `/api/follow_up` | `follow_up_api` | 内部/预留 |
| `GET` | `/api/memory_detail` | `memory_detail_api` | UI + CLI |
| `GET` | `/api/pending` | `pending_api` | MCP + CLI |
| `POST` | `/api/remember` | `remember_api` | UI + MCP + CLI |
| `POST` | `/api/pending_resolve` | `pending_resolve_api` | MCP + CLI |
| `POST` | `/api/adjudicate` | `adjudicate_preview_api` | MCP + CLI |
| `POST` | `/api/adjudicate_apply` | `adjudicate_apply_api` | CLI |
| `GET` | `/api/adjudicate_plans` | `adjudicate_plans_api` | MCP |
| `POST` | `/api/claim_review` | `claim_review_api` | UI |
| `POST` | `/api/v2/links/suggest` | `links_suggest_api` | MCP |
| `POST` | `/api/v2/links/normalize` | `links_normalize_api` | 内部/预留 |
| `POST` | `/api/memory_link` | `memory_link_api` | MCP |
| `POST` | `/api/improve` | `improve_api` | UI + MCP + CLI |
| `POST` | `/api/forget` | `forget_stale_api` | MCP + CLI |
| `GET` | `/api/v2/memories/archive` | `memories_archive_api` | UI + CLI |
| `POST` | `/api/v2/memories/restore` | `memories_restore_api` | UI + CLI |
| `POST` | `/api/v2/memories/edit` | `memory_edit_api` | UI |
| `POST` | `/api/v2/memories/rollback` | `memory_rollback_api` | UI |
| `POST` | `/api/v2/memories/validity` | `memory_validity_api` | 内部/预留 |
| `POST` | `/api/v2/memories/classify_dry_run` | `classify_dry_run_api` | 内部/预留 |
| `POST` | `/api/v2/memories/merge_dups` | `merge_dups_api` | 内部/预留 |
| `POST` | `/api/v2/memories/merge_dups_rollback` | `merge_dups_rollback_api` | 内部/预留 |
| `POST` | `/api/v2/memories/meta_update` | `meta_update_api` | 内部/预留 |
| `POST` | `/api/v2/memories/meta_rollback` | `meta_rollback_api` | 内部/预留 |
| `POST` | `/api/v2/memories/backfill_types` | `backfill_types_api` | 内部/预留 |
| `GET` | `/api/review_queue` | `review_queue_api` | CLI |
| `POST` | `/api/review_confirm` | `review_confirm_api` | CLI |

## 知识图谱、Wiki 与结晶（38）

| 方法 | 路径 | 处理函数 | 已知消费方 |
|---|---|---|---|
| `POST` | `/api/graph_search` | `graph_search` | MCP + CLI |
| `GET` | `/api/v2/graph/neighborhood` | `graph_neighborhood_api` | UI |
| `GET` | `/api/v2/graph/path` | `graph_path_v2_api` | UI |
| `POST` | `/api/v2/graph/interpret` | `graph_interpret_api` | UI |
| `GET` | `/api/v2/graph/interpret/{run_id}` | `graph_interpret_run_api` | UI |
| `GET` | `/api/v2/wiki/topics` | `wiki_topics_list_api` | UI + MCP + CLI |
| `POST` | `/api/v2/wiki/topics` | `wiki_topics_rebuild_api` | UI + CLI |
| `POST` | `/api/v2/wiki/topics/summarize` | `wiki_topics_summarize_api` | UI |
| `GET` | `/api/v2/wiki/overview` | `http::wiki_gen::wiki_overview_api` | 内部/预留 |
| `GET` | `/api/ontology` | `ontology_api` | UI + MCP |
| `POST` | `/api/ontology` | `ontology_save_api` | UI |
| `POST` | `/api/entity_merge_restore` | `entity_merge_restore_api` | UI |
| `GET` | `/api/entity_merge_candidates` | `entity_merge_candidates_api` | 内部/预留 |
| `POST` | `/api/entity_merge_preview` | `entity_merge_preview_api` | UI + CLI |
| `POST` | `/api/entity_merge_apply` | `entity_merge_apply_api` | UI + CLI |
| `POST` | `/api/ontology_validate` | `ontology_validate_api` | 内部/预留 |
| `GET` | `/api/crystals` | `crystals_api` | UI + MCP + CLI |
| `GET` | `/api/crystal_detail` | `crystal_detail_api` | UI |
| `GET` | `/api/graph` | `graph_api` | UI + MCP + CLI |
| `GET` | `/api/graph_bridges` | `graph_bridges_api` | MCP |
| `GET` | `/api/graph_path` | `graph_path_api` | 内部/预留 |
| `POST` | `/api/graph_rank` | `graph_rank_api` | 内部/预留 |
| `POST` | `/api/v2/graph/ask` | `graph_ask_api` | UI |
| `POST` | `/api/v2/export/wiki` | `wiki_export_api` | CLI |
| `GET` | `/api/memory_graph` | `memory_graph_api` | MCP + CLI |
| `GET` | `/api/wiki_list` | `wiki_list_api` | UI + MCP + CLI |
| `GET` | `/api/entity_detail` | `entity_detail_api` | UI + CLI |
| `POST` | `/api/wiki_gen` | `http::wiki_gen::wiki_gen_api` | UI + MCP + CLI |
| `POST` | `/api/wiki_rollback` | `wiki_rollback_api` | UI |
| `GET` | `/api/v2/graph/centrality` | `graph_centrality_api` | UI |
| `GET` | `/api/graph_insight` | `graph_insight_api` | 内部/预留 |
| `GET` | `/api/graph_insight_hist` | `graph_insight_hist_api` | MCP |
| `POST` | `/api/wiki_read` | `wiki_read_api` | UI + MCP + CLI |
| `POST` | `/api/v2/entities/delete` | `entities_delete_api` | UI + CLI |
| `POST` | `/api/v2/crystals/run` | `crystals_run_api` | UI + CLI |
| `POST` | `/api/v2/crystals/buckets/rebuild` | `crystal_buckets_rebuild_api` | 内部/预留 |
| `POST` | `/api/v2/crystals/legacy` | `crystal_legacy_api` | 内部/预留 |
| `GET` | `/api/wiki_top_entities` | `wiki_top_entities_api` | UI + CLI |

## 语料、文档与导入导出（27）

| 方法 | 路径 | 处理函数 | 已知消费方 |
|---|---|---|---|
| `GET` | `/docs` | `docs_page` | UI + CLI + 入口/基建 |
| `GET` | `/docs/` | `docs_page` | UI + CLI + 入口/基建 |
| `GET` | `/api/v2/integrations/doctor` | `integrations_doctor_api` | UI |
| `GET` | `/api/v2/sources` | `sources_list_api` | UI |
| `GET` | `/api/v2/sources/{file}` | `source_detail_api` | UI |
| `POST` | `/api/v2/sources/{file}/reparse` | `source_reparse_api` | UI |
| `POST` | `/api/v2/sources/{file}/distill` | `source_distill_api` | UI |
| `POST` | `/api/v2/sources/url` | `source_url_ingest_api` | UI |
| `POST` | `/api/v2/sources/{file}/ask` | `source_ask_api` | UI |
| `POST` | `/api/v2/sources/{file}/extract/apply` | `source_extract_apply_api` | UI |
| `GET` | `/api/v2/agent/runs/{run_id}/export` | `agent_run_export_api` | UI |
| `GET` | `/api/v2/chunk_override` | `chunk_override_get_api` | UI |
| `POST` | `/api/v2/chunk_override` | `chunk_override_api` | UI |
| `POST` | `/api/v2/chunk_override_delete` | `chunk_override_delete_api` | UI |
| `POST` | `/api/ingest` | `ingest_api` | MCP + CLI |
| `GET` | `/api/artifacts` | `artifacts_api` | UI + MCP |
| `GET` | `/api/artifact_detail` | `artifact_detail_api` | UI |
| `POST` | `/api/artifact_save` | `artifact_save_api` | UI + MCP |
| `POST` | `/api/v2/import/nmem` | `nmem_import_api` | UI |
| `POST` | `/api/v2/sources/report` | `source_report_api` | UI |
| `POST` | `/api/artifact_append` | `artifact_append_api` | 内部/预留 |
| `POST` | `/api/add_document` | `add_document_api` | UI + MCP + CLI |
| `POST` | `/api/doc_supplement` | `doc_supplement_api` | MCP + CLI |
| `POST` | `/api/write_document` | `write_document_api` | UI + MCP + CLI |
| `GET` | `/api/doctor` | `doctor_api` | CLI |
| `POST` | `/api/export` | `export_api` | CLI |
| `POST` | `/api/v2/export/capsule` | `export_capsule_api` | UI + CLI |

## 会话采集与检索（16）

| 方法 | 路径 | 处理函数 | 已知消费方 |
|---|---|---|---|
| `GET` | `/api/v2/sessions` | `session_index::sessions_v2_list_api` | UI + CLI |
| `GET` | `/api/v2/sessions/search` | `session_index::sessions_v2_search_api` | UI + MCP + CLI |
| `GET` | `/api/v2/sessions/status` | `session_index::sessions_v2_status_api` | CLI |
| `GET` | `/api/v2/sessions/detail` | `session_index::session_v2_detail_query_api` | UI |
| `GET` | `/api/v2/sessions/export` | `session_index::session_v2_export_api` | UI + CLI |
| `POST` | `/api/v2/sessions/rename` | `session_index::session_v2_rename_api` | UI + CLI |
| `POST` | `/api/v2/sessions/delete` | `session_index::session_v2_delete_api` | UI + CLI |
| `POST` | `/api/v2/sessions/sync_meta` | `session_index::sessions_v2_sync_meta_api` | CLI |
| `GET` | `/api/v2/sessions/{key}` | `session_index::session_v2_detail_api` | UI + CLI |
| `GET` | `/api/session_scan` | `session_scan_api` | UI + MCP + CLI |
| `POST` | `/api/session_autoimport` | `http::sessions::session_autoimport_api` | CLI |
| `POST` | `/api/session_import` | `http::sessions::session_import_api` | MCP + CLI |
| `POST` | `/api/v2/sessions/import_batch` | `http::sessions::sessions_import_batch_api` | UI |
| `POST` | `/api/session_upload` | `http::sessions::session_upload_api` | MCP + CLI |
| `GET` | `/api/auth/sessions` | `auth_sessions_api` | UI |
| `POST` | `/api/auth/session_revoke` | `auth_session_revoke_api` | UI |

## 空间管理（7）

| 方法 | 路径 | 处理函数 | 已知消费方 |
|---|---|---|---|
| `GET` | `/api/spaces` | `spaces_list_api` | UI |
| `POST` | `/api/spaces` | `spaces_create_api` | UI |
| `POST` | `/api/v2/spaces/sharing` | `spaces_sharing_api` | UI |
| `GET` | `/api/v2/spaces/stats` | `spaces_stats_api` | UI |
| `POST` | `/api/v2/spaces/rename` | `spaces_rename_api` | UI |
| `POST` | `/api/v2/spaces/archive` | `spaces_archive_api` | UI |
| `POST` | `/api/v2/spaces/delete` | `spaces_delete_api` | UI |

## 队列、Agent、自动化与简报（41）

| 方法 | 路径 | 处理函数 | 已知消费方 |
|---|---|---|---|
| `GET` | `/skill.md` | `skill_md_page` | CLI + 入口/基建 |
| `GET` | `/api/v2/automations` | `automation_definitions_api` | UI |
| `POST` | `/api/v2/automations` | `automation_definition_create_api` | UI |
| `POST` | `/api/v2/automations/{id}/confirm` | `automation_definition_confirm_api` | UI |
| `POST` | `/api/v2/automations/{id}/pause` | `automation_definition_pause_api` | UI |
| `POST` | `/api/v2/automations/{id}/resume` | `automation_definition_resume_api` | UI |
| `POST` | `/api/v2/automations/{id}/schedule` | `automation_schedule_update_api` | UI |
| `GET` | `/api/v2/automations/{id}/budget` | `automation_budget_api` | UI |
| `POST` | `/api/v2/automations/{id}/run` | `automation_run_start_api` | UI |
| `GET` | `/api/v2/automation-runs` | `automation_runs_api` | UI |
| `POST` | `/api/v2/automation-runs/{id}/stop` | `automation_run_stop_api` | UI |
| `POST` | `/api/v2/automation-runs/{id}/retry` | `automation_run_retry_api` | UI |
| `GET` | `/api/v2/automation-usage` | `automation_usage_api` | UI |
| `GET` | `/api/v2/agent-tasks` | `agent_tasks_api` | UI |
| `POST` | `/api/v2/agent-tasks` | `agent_task_create_api` | UI |
| `POST` | `/api/v2/agent-tasks/{id}/activate` | `agent_task_activate_api` | UI |
| `POST` | `/api/v2/agent-tasks/{id}/run` | `agent_task_run_api` | UI |
| `POST` | `/api/v2/agent-tasks/{id}/update` | `crate::agent::agent_task_update_api` | UI |
| `GET` | `/api/v2/agent-tasks/{id}/plans` | `agent_plans_api` | UI |
| `POST` | `/api/v2/agent-tasks/{id}/plans` | `agent_plan_create_api` | UI |
| `GET` | `/api/v2/agent-tasks/{id}/runs` | `agent_runs_api` | UI |
| `GET` | `/api/v2/agent/runs/{run_id}/files` | `agent_run_files_api` | UI |
| `GET` | `/api/briefing` | `briefing_route_api` | UI + MCP + CLI |
| `GET` | `/api/skill_list` | `skill_list_api` | UI + MCP + CLI |
| `GET` | `/api/queue` | `queue_api` | UI + MCP + CLI |
| `POST` | `/api/queue/add` | `queue_add_api` | UI + MCP + CLI |
| `POST` | `/api/queue/cancel` | `queue_cancel_api` | UI + CLI |
| `POST` | `/api/queue/retry` | `queue_retry_api` | 内部/预留 |
| `GET` | `/api/queue_log` | `queue_log_api` | 内部/预留 |
| `POST` | `/api/v2/queue/retry` | `queue_retry_v2_api` | UI |
| `GET` | `/api/v2/queue/log/{id}` | `queue_log_v2_api` | UI |
| `GET` | `/api/queue_status` | `queue_status_api` | MCP + CLI |
| `POST` | `/api/skill_add` | `skill_add_api` | UI + CLI |
| `POST` | `/api/skill_drop` | `skill_drop_api` | UI + CLI |
| `GET` | `/api/skill_discover` | `skill_discover_api` | CLI |
| `POST` | `/api/skill_discover` | `skill_discover_enqueue_api` | CLI |
| `GET` | `/api/v2/skills/proposals` | `skill_proposals_api` | UI |
| `POST` | `/api/v2/skills/propose` | `skill_propose_api` | UI |
| `POST` | `/api/v2/skills/bench` | `skill_bench_api` | UI |
| `POST` | `/api/v2/skills/apply` | `skill_apply_api` | UI |
| `POST` | `/api/v2/skills/outcome` | `skill_outcome_api` | UI |

## 远程访问与身份配对（24）

| 方法 | 路径 | 处理函数 | 已知消费方 |
|---|---|---|---|
| `GET` | `/remote-api/v1/capabilities` | `remote_capabilities` | 内部/预留 |
| `GET` | `/remote-api/v1/whoami` | `remote_whoami` | UI + CLI |
| `GET` | `/remote-api/v1/spaces` | `remote_spaces` | 内部/预留 |
| `POST` | `/remote-api/v1/search` | `remote_search` | 内部/预留 |
| `GET` | `/remote-api/v1/memories` | `remote_memories` | 内部/预留 |
| `GET` | `/remote-api/v1/memory` | `remote_memory` | 内部/预留 |
| `GET` | `/remote-api/v1/graph` | `remote_graph` | 内部/预留 |
| `POST` | `/remote-api/v1/drafts` | `remote_drafts` | 内部/预留 |
| `GET` | `/remote-api/v1/sync-status` | `remote_sync_status` | 内部/预留 |
| `ANY` | `/remote-api/{*rest}` | `remote_not_found` | UI + CLI |
| `GET` | `/remote` | `remote_ui_index` | UI + CLI + 入口/基建 |
| `GET` | `/remote/` | `remote_ui_index` | UI + CLI + 入口/基建 |
| `GET` | `/remote/{file}` | `remote_ui_file` | UI + CLI + 入口/基建 |
| `GET` | `/api/v2/remote/users` | `remote_users_api` | UI |
| `POST` | `/api/v2/remote/users` | `remote_users_upsert_api` | UI |
| `POST` | `/api/v2/remote/users/delete` | `remote_users_delete_api` | UI |
| `GET` | `/api/v2/remote/key` | `remote_key_api` | UI |
| `POST` | `/api/v2/remote/key/rotate` | `remote_key_rotate_api` | UI |
| `POST` | `/api/v2/remote/start` | `remote_start_api` | UI |
| `POST` | `/api/v2/remote/stop` | `remote_stop_api` | UI |
| `GET` | `/api/v2/remote/status` | `remote_status_api` | UI |
| `POST` | `/api/v2/remote/public_url` | `remote_public_url_api` | UI |
| `POST` | `/api/v2/remote_pair` | `remote_pair_api` | UI + CLI |
| `GET` | `/api/v2/remote_pair/redeem` | `remote_pair_redeem_api` | UI + CLI |

## 多端双向同步（8）

| 方法 | 路径 | 处理函数 | 已知消费方 |
|---|---|---|---|
| `POST` | `/api/sync/push` | `sync_push_api` | 内部/预留 |
| `GET` | `/api/sync/pull` | `sync_pull_api` | 内部/预留 |
| `GET` | `/api/sync/status` | `sync_status_api` | 内部/预留 |
| `GET` | `/api/sync/capabilities` | `sync_capabilities_api` | 内部/预留 |
| `POST` | `/api/sync/blob/{id}/init` | `sync_blob_init_api` | 内部/预留 |
| `POST` | `/api/sync/blob/{id}/chunk` | `sync_blob_chunk_api` | 内部/预留 |
| `POST` | `/api/sync/blob/{id}/complete` | `sync_blob_complete_api` | 内部/预留 |
| `GET` | `/api/sync/blob/{id}/status` | `sync_blob_status_api` | 内部/预留 |

## 系统、认证、模型与基建（88）

| 方法 | 路径 | 处理函数 | 已知消费方 |
|---|---|---|---|
| `GET` | `/` | `inline handler` | 入口/基建 |
| `GET` | `/api/runtime` | `runtime_api` | 内部/预留 |
| `POST` | `/mcp` | `mcp_http_api` | CLI + 入口/基建 |
| `GET` | `/mcp` | `mcp_get_reject` | CLI + 入口/基建 |
| `GET` | `/updater/latest.json` | `updater_latest` | 入口/基建 |
| `GET` | `/updater/{file}` | `updater_file` | CLI + 入口/基建 |
| `GET` | `/api/v2/objects/resolve` | `object_resolve_api` | UI |
| `GET` | `/api/v2/asof/joint` | `asof_joint_api` | 内部/预留 |
| `GET` | `/api/v2/health/metrics` | `health_metrics_api` | UI |
| `GET` | `/api/v2/upgrade/status` | `http::upgrade::upgrade_status_api` | UI |
| `GET` | `/api/v2/integrations` | `integrations_api` | UI |
| `GET` | `/api/v2/threads/{file}/messages` | `thread_messages_api` | 内部/预留 |
| `GET` | `/api/v2/threads/{file}/derivations` | `thread_derivations_api` | 内部/预留 |
| `GET` | `/api/v2/handoffs` | `http::sessions::handoffs_list_api` | UI + CLI |
| `POST` | `/api/v2/handoffs/emit` | `http::sessions::handoff_emit_api` | CLI |
| `POST` | `/api/v2/handoffs/claim` | `http::sessions::handoff_claim_api` | CLI |
| `POST` | `/api/v2/thread-messages/distill/apply` | `thread_distill_apply_api` | UI |
| `GET` | `/api/v2/fs_write_status` | `fs_write_status_api` | UI |
| `POST` | `/api/v2/kg/slim` | `kg::kg_entity_slim_api` | CLI |
| `GET` | `/api/v2/labels` | `labels_list_api` | UI |
| `POST` | `/api/v2/labels/rename` | `labels_rename_api` | 内部/预留 |
| `GET` | `/api/stats` | `stats_api` | UI + MCP + CLI |
| `GET` | `/api/query_stats` | `query_stats_api` | 内部/预留 |
| `POST` | `/api/maint/i8-backfill` | `i8_backfill_api` | 内部/预留 |
| `GET` | `/api/governance/shadow-report` | `shadow_report_api` | UI |
| `POST` | `/api/retrieval/engine` | `retrieval_engine_post` | UI |
| `GET` | `/api/v2/stats/activity` | `stats_activity_api` | UI |
| `GET` | `/api/v2/stats/ledger` | `stats_ledger_api` | UI |
| `GET` | `/api/v2/stats/jobs` | `stats_jobs_api` | 内部/预留 |
| `GET` | `/api/v2/stats/governance` | `stats_governance_api` | UI |
| `GET` | `/api/v2/stats/embed_cache` | `stats_embed_cache_api` | 内部/预留 |
| `GET` | `/ui` | `ui_index` | UI + CLI |
| `GET` | `/ui/` | `ui_index` | UI + CLI |
| `GET` | `/ui/favicon.svg` | `inline handler` | 内部/预留 |
| `GET` | `/ui/manifest.webmanifest` | `inline handler` | 内部/预留 |
| `GET` | `/api/backup/create` | `backup_create_api` | UI |
| `GET` | `/api/backup/history` | `backup_history_api` | UI |
| `POST` | `/api/admin/reprocess` | `admin_reprocess_api` | 内部/预留 |
| `POST` | `/api/admin/backfill_occurred` | `admin_backfill_occurred_api` | 内部/预留 |
| `GET` | `/api/admin/lock_probes` | `lock_probes_api` | CLI |
| `POST` | `/api/backup/restore` | `backup_restore_api` | UI |
| `GET` | `/api/backup/settings/create` | `settings_backup_create_api` | UI |
| `GET` | `/api/backup/settings/history` | `settings_backup_history_api` | UI |
| `POST` | `/api/backup/settings/restore` | `settings_backup_restore_api` | UI |
| `GET` | `/ui/assets/{file}` | `ui_asset` | 内部/预留 |
| `GET` | `/api/v2/storage` | `storage_stats_api` | UI |
| `GET` | `/api/v2/views` | `views_api` | UI |
| `POST` | `/api/v2/views` | `views_post_api` | UI |
| `DELETE` | `/api/v2/views/{id}` | `views_delete_api` | UI |
| `GET` | `/api/intelligence` | `intelligence_api` | UI |
| `POST` | `/api/intelligence` | `intelligence_post` | UI |
| `GET` | `/api/config` | `config_api` | UI |
| `POST` | `/api/config` | `config_post` | UI |
| `GET` | `/api/threads` | `threads_api` | 内部/预留 |
| `GET` | `/api/thread_detail` | `thread_detail_api` | 内部/预留 |
| `GET` | `/api/charts` | `charts_api` | 内部/预留 |
| `POST` | `/api/kg/invalidate` | `kg_invalidate_api` | UI |
| `GET` | `/api/kg/edges` | `kg_edges_api` | UI |
| `GET` | `/api/v2/objects/browse` | `objects_browse_api` | UI |
| `GET` | `/api/v2/lineage` | `lineage_v2_api` | UI |
| `GET` | `/api/activity` | `activity_api` | UI |
| `GET` | `/api/model_slots` | `model_slots_api` | UI |
| `GET` | `/api/llm_config` | `llm_config_get` | 内部/预留 |
| `POST` | `/api/llm_config` | `llm_config_post` | 内部/预留 |
| `GET` | `/api/v2/llm/health` | `llm_health_api` | UI |
| `GET` | `/api/v2/llm/models` | `llm_models_api` | UI |
| `GET` | `/api/v2/token_budget` | `token_budget_api` | UI |
| `GET` | `/api/model_status` | `model_status_api` | UI |
| `POST` | `/api/model_download` | `model_download_api` | UI |
| `GET` | `/api/local_llm/status` | `local_llm_status_api` | UI |
| `POST` | `/api/local_llm/download` | `local_llm_download_api` | UI |
| `POST` | `/api/model_test` | `http::model_test::model_test_api` | UI |
| `POST` | `/api/model_slots_save` | `model_slots_save_api` | UI |
| `GET` | `/api/audit_log` | `audit_log_api` | UI + CLI |
| `GET` | `/api/v2/logs/runtime` | `runtime_log_api` | UI |
| `GET` | `/api/v2/kernel_log` | `kernel_log_api` | 内部/预留 |
| `POST` | `/api/v2/client_log` | `client_log_api` | UI |
| `GET` | `/api/sleep_stats` | `sleep_stats_api` | 内部/预留 |
| `POST` | `/api/v2/modules/attribute` | `module_attribute_api` | 内部/预留 |
| `GET` | `/api/cognitive_tag` | `cognitive_tag_api` | 内部/预留 |
| `GET` | `/api/bg_features` | `bg_features_api` | 内部/预留 |
| `GET` | `/api/auth/status` | `auth_status_api` | UI |
| `POST` | `/api/auth/init` | `auth_init_api` | UI |
| `POST` | `/api/auth/login` | `auth_login_api` | UI |
| `POST` | `/api/auth/logout` | `auth_logout_api` | 内部/预留 |
| `POST` | `/api/auth/password` | `auth_password_api` | UI |
| `GET` | `/api/auth/cli_token` | `auth_cli_token_api` | UI |
| `POST` | `/api/auth/cli_token` | `auth_cli_token_api` | UI |

## MCP 工具映射表（53 工具）

| # | MCP 工具名 | 代理端点 |
|---|---|---|
| 1 | `search_work_memory` | `POST /api/search` |
| 2 | `recall_memory` | `GET /api/memories` |
| 3 | `remember` | `POST /api/remember` |
| 4 | `add_document` | `POST /api/add_document` |
| 5 | `list_pending_memories` | `GET /api/pending` |
| 6 | `resolve_pending_memory` | `POST /api/pending_resolve` |
| 7 | `graph_search` | `POST /api/graph_search` |
| 8 | `upload_session` | `POST /api/session_upload` |
| 9 | `doc_link_supplement` | `POST /api/doc_supplement` |
| 10 | `write_document` | `POST /api/write_document` |
| 11 | `scan_sessions` | `GET /api/session_scan` |
| 12 | `import_session` | `POST /api/session_import` |
| 13 | `improve_memory` | `POST /api/improve` |
| 14 | `recall_with_evidence` | `GET /api/recall_evidence` |
| 15 | `forget_stale_memories` | `POST /api/forget` |
| 16 | `list_flags` | `GET /api/flags` |
| 17 | `resolve_flag` | `POST /api/flag_resolve` |
| 18 | `list_crystals` | `GET /api/crystals` |
| 19 | `get_briefing` | `GET /api/briefing` |
| 20 | `related_entities` | `GET /api/graph_bridges` |
| 21 | `wiki_list` | `GET /api/wiki_list` |
| 22 | `wiki_read` | `POST /api/wiki_read` |
| 23 | `wiki_gen` | `POST /api/wiki_gen` |
| 24 | `wiki_topics` | `GET /api/v2/wiki/topics` |
| 25 | `queue_status` | `GET /api/queue_status` |
| 26 | `queue_add` | `POST /api/queue/add` |
| 27 | `queue_jobs` | `GET /api/queue` |
| 28 | `evolve_chain` | `GET /api/memory_graph` |
| 29 | `adjudicate` | `POST /api/adjudicate` |
| 30 | `entity_search` | `GET /api/graph` |
| 31 | `topics_list` | `GET /api/graph_insight_hist` |
| 32 | `memory_link` | `POST /api/memory_link` |
| 33 | `kg_stats` | `GET /api/stats` |
| 34 | `follow_up` | `GET /api/follow_ups` |
| 35 | `skill_report` | `GET /api/skill_list` |
| 36 | `artifact_create` | `POST /api/artifact_save` |
| 37 | `artifact_update` | `POST /api/artifact_save` |
| 38 | `session_search` | `GET /api/session_scan` |
| 39 | `ontology_read` | `GET /api/ontology` |
| 40 | `memories_recent` | `GET /api/memories` |
| 41 | `artifacts_list` | `GET /api/artifacts` |
| 42 | `adjudicate_plans` | `GET /api/adjudicate_plans` |
| 43 | `adjudicate_apply` | `POST /api/v2/review/act` |
| 44 | `extract_memories` | `POST /api/extract_memories` |
| 45 | `claims_check` | `POST /api/claims_check` |
| 46 | `memory_relation_suggest` | `POST /api/v2/links/suggest` |
| 47 | `ingest_corpus` | `POST /api/ingest` |
| 48 | `fs_find` | `GET /api/v2/fs` |
| 49 | `fs_write` | `POST /api/v2/fs` |
| 50 | `context_bundle` | `GET /api/v2/context/bundle` |
| 51 | `context_pack` | `POST /api/v2/context/pack` |
| 52 | `impact_scan` | `POST /api/v2/impact/scan` |
| 53 | `search_sessions` | `GET /api/v2/sessions/search` |
