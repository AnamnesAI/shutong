# Contributing to Shutong

Thank you for contributing to Shutong! Please keep changes focused, preserve existing HTTP/CLI/MCP contracts unless explicitly approved, and never include personal paths, private domains, real credentials, or internal business data in code, docs, or test fixtures.

See [ARCHITECTURE.md](ARCHITECTURE.md) for the full module map and dependency rules.

## Branch and review policy

Keep `main` stable. All changes must go through a dedicated branch and a reviewed pull request targeting `main`. Direct development, commits, and pushes to `main` are prohibited, including for urgent fixes.

Use one branch per task. Choose a short lowercase description with hyphens.

| Prefix | Purpose | Example |
|---|---|---|
| `feature/` (or `feat/`) | New functionality | `feature/client-version-history` |
| `fix/` | Bug fixes | `fix/restore-selection` |
| `refactor/` | Internal restructuring | `refactor/session-parser` |
| `docs/` | Documentation and contributor guidance | `docs/branch-policy` |
| `chore/` | Release version bumps, CI, build tooling, and maintenance | `chore/bump-beta11` |
| `test/` | Test-only additions or stabilization | `test/year-agnostic-schedule` |
| `hotfix/` | Urgent release fixes | `hotfix/startup-crash` |

### Start a task

Check the current branch, pending changes, worktrees, and remote names. Identify the upstream GitHub repository `AnamnesAI/shutong` before fetching. In a checkout with multiple remotes, `origin` may point elsewhere.

This example assumes the upstream remote is named `github`. Substitute your actual upstream remote and task name. Give each concurrent contributor or agent a separate worktree.

~~~bash
git status -sb
git worktree list
git remote
git fetch github refs/heads/main:refs/remotes/github/main
git worktree add --no-track -b fix/restore-selection ../shutong-restore-selection github/main
cd ../shutong-restore-selection
git branch --show-current
~~~

Keep unrelated local changes in their original worktree. Never bring private branches or their history into the public project. Verify the effective Git author and committer on the new branch before committing.

### Submit and merge

1. Review the full diff, including new files. Run the [local checks](#local-verification-isolated-environment) and the OSS audit. Reserve `bash scripts/oss_audit.sh --history` for release checks on `main`.
2. Push only the task branch to your fork or authorized GitHub remote. For the example above, a maintainer with write access can use `git push github refs/heads/fix/restore-selection:refs/heads/fix/restore-selection`. Never force-push, mirror, or push all refs.
3. Open a pull request against `AnamnesAI/shutong:main`. Describe the problem, the change, test results, and any upgrade or rollback implications. Mark work-in-progress pull requests as draft until local checks pass; ready-for-review pull requests may be opened directly once local checks are green. Address review comments on the same branch.
4. A maintainer merges through GitHub after review approval and successful required checks. In a single-maintainer setup where GitHub blocks self-approval on a protected branch, a repository admin may use `--admin` only after all required status checks are green and self-review/local parity checks are recorded in the pull request; never bypass failing checks. Resolve failures first and disclose any unverified platforms.
5. After the merge, confirm the worktree is clean and contains no unmerged work. Remove the completed task worktree and delete its local and remote branches when authorized.

## Shortest Path: Add a UI Page

Follow [docs/UI-STYLE-GUIDE.md](docs/UI-STYLE-GUIDE.md) for theme tokens, existing component primitives, interaction patterns, and i18n rules.

1. Create `desktop/ui/src/features/<feature>/<Feature>Page.tsx` (keep pure non-component helpers in `.ts` files to satisfy `react/only-export-components`, and use `import type` / `export type` per `verbatimModuleSyntax`).
2. Add user-facing text keys in `desktop/ui/src/i18n/locales/en.ts` and `desktop/ui/src/i18n/locales/zh-CN.ts` (avoid hardcoded CJK in components).
3. Wire navigation in `desktop/ui/src/App.tsx` (or re-export from `desktop/ui/src/workspace.tsx` if keeping compatibility). Do **not** import from `workspace.tsx` inside `features/` or `shared/`.
4. Verify in `desktop/ui`:
   ```bash
   npx --no-install tsc -b && npm run build && npm run lint && npm test
   ```

## Shortest Path: Add a Kernel HTTP Endpoint

Follow [docs/BACKEND-CODING-STANDARDS.md](docs/BACKEND-CODING-STANDARDS.md) for crate boundaries, auth/rate-limit ordering, read-only discipline, locking, and cross-platform path rules.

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

## Release Process

Releases are automated via `.github/workflows/release.yml` when pushing a version tag (`vX.Y.Z`):

1. **Standard cloud release**: Tag push triggers `gate` -> `build-macos-arm64` + `build-linux-x64` -> `publish` (creates a Draft GitHub Release with `latest.json` and `SHA256SUMS.txt`).
2. **Hybrid fallback (when `macos-15` runners queue or fail)**:
   - On tag push, `publish-linux-draft` automatically creates a Draft Release with Linux artifacts if `build-linux-x64` succeeds and `build-macos-arm64` does not (or run `release.yml` manually with `mode=linux-only-draft` and `tag=vX.Y.Z`).
   - Build macOS arm64 locally with path remapping and binary leak checks via `scripts/build_macos_release_local.sh --tag vX.Y.Z --upload-draft vX.Y.Z`.
   - Finalize the Draft Release in the cloud via `gh workflow run release.yml -f tag=vX.Y.Z -f mode=finalize-draft` (signs `.app.tar.gz` if `.sig` is absent, cryptographically verifies the signature with `minisign -Vm`, generates `latest.json` and `SHA256SUMS.txt`, and updates draft release notes).
3. **Local pre-release verification**: Run `scripts/release_check.sh` (or `ST_RELEASE_ALLOW_NO_BUNDLE=1 bash scripts/release_check.sh` for CLI/workspace verification without a macOS `.app` bundle). Eval gates automatically `SKIP` in clean open-source checkouts unless `docs/evals/MODEL.lock` (from `st-cli eval --lock-model`) or `ST_REQUIRE_EVAL=1` is configured.

## Security & Open-Source Hygiene

- Use synthetic test data only; never commit `data/`, `corpus/inbox/`, keys, signing artifacts, or local configs.
- Keep `crates/shutong-home/` pure `std` with no model, DB, or HTTP dependencies.
- See [SECURITY.md](SECURITY.md) for reporting vulnerabilities.
