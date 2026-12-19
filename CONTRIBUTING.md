# Contributing to Shutong

Thank you for contributing to Shutong! Please keep changes focused, preserve existing HTTP/CLI/MCP contracts unless explicitly approved, and never include personal paths, private domains, real credentials, or internal business data in code, docs, or test fixtures.

See [ARCHITECTURE.md](ARCHITECTURE.md) for the full module map and dependency rules.

## Shortest Path: Add a UI Page

1. Create `desktop/ui/src/features/<feature>/<Feature>Page.tsx` (keep pure non-component helpers in `.ts` files to satisfy `react/only-export-components`, and use `import type` / `export type` per `verbatimModuleSyntax`).
2. Add user-facing text keys in `desktop/ui/src/i18n/locales/en.ts` and `desktop/ui/src/i18n/locales/zh-CN.ts` (avoid hardcoded CJK in components).
3. Wire navigation in `desktop/ui/src/App.tsx` (or re-export from `desktop/ui/src/workspace.tsx` if keeping compatibility). Do **not** import from `workspace.tsx` inside `features/` or `shared/`.
4. Verify in `desktop/ui`:
   ```bash
   npx --no-install tsc -b && npm run build && npm run lint && npm test
   ```

## Shortest Path: Add a Kernel HTTP Endpoint

1. Add the handler in `apps/kernel/src/http/<domain>.rs` (new module exported via `apps/kernel/src/http/mod.rs`) using explicit `crate::*` imports. Keep blocking DB/disk work inside `tokio::task::spawn_blocking`, and never hold a SQLite transaction across `.await`.
2. Register the `.route("/api/...", ...)` in `apps/kernel/src/lib.rs` (preserving existing middleware order: inner `http_log_mw`, outer `remote_auth_mw`).
3. If you added or removed any `.rs` file under `apps/kernel/src/` or `crates/*/src/`, update both `RUNTIME_FINGERPRINT_INPUTS` and `RUNTIME_FINGERPRINT_INPUT_PATHS` in `apps/kernel/src/conn.rs` in **strict lexicographic order** (using repo-relative `/` separators).
4. Regenerate and review the API inventory:
   ```bash
   python3 -B scripts/gen_api_inventory.py
   python3 -I -B scripts/gen_api_inventory_test.py
   ```
5. If an endpoint is exposed as an MCP tool, update `crates/shutong-client/src/mcp_tools.rs` and the corresponding MCP docs (`docs/MCP-RUST-DESIGN.md` / `docs/CLI-GUIDE.md`).

## Local Verification (Isolated Environment)

Always run tests with an isolated temporary `HOME` and `ST_HOME`, with `ST_VAULT=0` and `ST_AUTH_MIRROR=0`, so tests never touch your real keychain or live Shutong data:

```bash
TMP_BASE=$(mktemp -d)
mkdir -p "$TMP_BASE/home" "$TMP_BASE/st_home"

# Build UI first (apps/kernel/build.rs embeds desktop/ui/dist)
(cd desktop/ui && npx --no-install tsc -b && npm run build && npm run lint && npm test)

# Rust checks, tests & lightweight client dependency guard
HOME="$TMP_BASE/home" ST_HOME="$TMP_BASE/st_home" ST_VAULT=0 ST_AUTH_MIRROR=0 \
  cargo check --locked --workspace --all-targets
HOME="$TMP_BASE/home" ST_HOME="$TMP_BASE/st_home" ST_VAULT=0 ST_AUTH_MIRROR=0 \
  cargo test --locked --workspace --no-fail-fast
python3 -B scripts/check_lightweight_deps.py

# Docs & OSS audit
(cd docs && npm run build)
python3 -I -B scripts/oss_audit_test.py
bash scripts/oss_audit.sh
```

## Security & Open-Source Hygiene

- Use synthetic test data only; never commit `data/`, `corpus/inbox/`, keys, signing artifacts, or local configs.
- Keep `crates/shutong-home/` pure `std` with no model, DB, or HTTP dependencies.
- See [SECURITY.md](SECURITY.md) for reporting vulnerabilities.
