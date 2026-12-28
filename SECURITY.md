# Security Policy

## Reporting a Vulnerability

Please do **not** open a public GitHub issue for security vulnerabilities.

Instead, report suspected security issues via GitHub Private Vulnerability Reporting (Security → Advisories → Report a vulnerability) or email **security@perturn.ai**.

Please include:
- A clear description of the vulnerability and affected crate/command
- Steps to reproduce or a minimal proof of concept
- Any suggested mitigation or patch

We aim to acknowledge reports within 48 hours and coordinate a fix before public disclosure.

## Security Design Highlights

- `unsafe_code = "deny"` across the workspace (platform credential wrappers are isolated and zero-wiped).
- Credentials are stored in OS-native credential stores (Windows DPAPI, macOS Keychain, Linux Secret Service) with `0700`/`0600` private permissions on disk.
- Project-local executable configs (`.perturn/mcp.json`, `.perturn/hooks.toml`, `.perturn/plugins/`) require explicit workspace trust SHA-256 pins (`perturn trust`).
- Plugin hooks, stdio MCP servers, and remote plugin installs execute with scrubbed environments, HTTPS-only clone validation, and SSRF guards.
- Release binaries are distributed with `SHA256SUMS.txt` verified before replacement by `perturn update`.
