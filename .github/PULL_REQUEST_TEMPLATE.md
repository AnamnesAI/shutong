## Summary

<!-- Describe the problem and the user-visible outcome. -->

## Changes

- 

## Verification

- [ ] `bash scripts/oss_audit.sh`
- [ ] Relevant tests executed in an isolated temporary `HOME` and `ST_HOME` (`ST_VAULT=0 ST_AUTH_MIRROR=0`)
- [ ] Docs/API inventory updated if routes, CLI commands, or MCP tools changed
- [ ] Follows [UI Style Guide](../docs/UI-STYLE-GUIDE.md) / [Backend Coding Standards](../docs/BACKEND-CODING-STANDARDS.md) where applicable
- [ ] i18n keys added in both `en.ts` and `zh-CN.ts` if Web UI text changed (`npm test`)

<!-- Paste concise command results and list any unverified platforms. -->

## Upgrade / Rollback Impact

<!-- Note any schema change, config migration, binary compatibility, or rollback requirement. Write "None" if not applicable. -->

## Open-Source Hygiene Checklist

- [ ] No real credentials, tokens, private domains, internal IPs, or personal home paths
- [ ] Only synthetic test data and fixtures
- [ ] No private branch history or unrelated local changes included
