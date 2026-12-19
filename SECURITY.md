# Security Policy

## Reporting a Vulnerability

If you discover a security vulnerability in Shutong, please do not disclose it in a public issue before maintainers have had a chance to review and patch it.

Please open a private security advisory in the repository (e.g., GitHub Security Advisories) with:

- A clear description of the issue and affected component (`st-kernel`, `st-cli`, `st-mcp`, Desktop/Android shell, or Web UI)
- Steps to reproduce or a minimal proof of concept
- Potential impact and any suggested remediation

## Self-Hosting & Deployment Hardening

1. **Always terminate TLS in front of remote access**: `st-kernel` binds `127.0.0.1:8431` by default. When exposing it remotely, place it behind an HTTPS reverse proxy (Nginx, Traefik, Caddy, or Cloudflare Tunnel) and enable authentication (`ST_TRUST_REMOTE_AUTH=1` / full-chain root auth).
2. **Protect access keys and machine tokens**: Store keys in OS keychain or `0600` local files. Never embed keys, pairing links, or internal endpoints in builds or public configs.
3. **No hardcoded endpoints or credentials**: Official open-source builds contain zero hardcoded personal servers, update URLs, or signing keys. Configure custom update channels explicitly via `ST_UPDATE_ENDPOINT` or `ST_UPDATER_BASE`.
4. **Remote shell isolation**: Remote Web UI origins and the Android shell intentionally grant zero Tauri native IPC privileges to remote pages.
