# Performance Benchmarks

Measured on Windows (`x86_64-pc-windows-msvc`) using the stripped thin-LTO release binary (`cargo build --release -p perturn-cli`, `lto = "thin"`, `codegen-units = 1`, `strip = true`, `panic = "abort"`).

## Measured `perturn-cli` Metrics

| Metric | `perturn-cli` (Rust, Measured) | Legacy `@perturn/harness` (Bun + `pi` Baseline) |
| --- | --- | --- |
| Distributable size (`v0.4.0`) | **15.71 MiB** (`16,470,528` bytes, single binary) | ~95–130 MiB (Bun runtime + `node_modules` + WASM) |
| External runtime required | **None** (native binary, bundled SQLite + `rustls` + `resvg`) | Bun / Node.js runtime |
| Cold start (`--version`, 5-run median) | **15.3 ms** | ~180–350 ms |
| Cold start (`--help`, 5-run median) | **14.9 ms** | ~200–400 ms |
| `perturn doctor` (config + DPAPI store check, 3-run median) | **21.3 ms** | ~400–700 ms |
| Subagent execution model | In-process Tokio tasks (~1–2 MB delta per subagent) + parallel git worktrees (`/batch`) | Child OS processes / worker isolates (~40–80 MB each) |
| Workspace search (`grep` / `glob`) | In-process `ignore` + `grep-searcher` (ripgrep core) | Spawns external `rg` subprocess per call |
| Image + SVG rasterization | Native `image` + `resvg` + Kitty/iTerm2/Sixel/half-block renderers (zero WASM shim) | `photon` WASM + Node/Bun polyfills |

## What Is Included Inside the 15.71 MiB Binary

- 4 native streaming LLM wire adapters (OpenAI Chat, Anthropic Messages, OpenAI Responses, Google Gemini Native) over `reqwest` + `rustls` with portable `ReasoningEffort` support.
- Bundled SQLite 3 (`rusqlite`) with WAL session trees, `/fork`, `/export`, compaction checkpoints, and legacy `pi` JSONL importer.
- Full `ratatui` TUI with `syntect` syntax highlighting, native Unicode graph rendering, `image` + `resvg` SVG rasterizer, Kitty/iTerm2/Sixel native graphics + half-block fallback, clipboard image paste, drag-to-copy mouse selection, and custom statusline support.
- Native coding tools including pure-Rust `grep`/`glob`, atomic multi-file `apply_patch`, native LSP client + post-edit diagnostics, OS command sandboxing (`bwrap`/Seatbelt/Windows restricted execution), parallel git worktree fan-out (`batch`/`/batch` + `worktree`), SSRF-hardened web tools, and customizable client-side secret redaction.
- Native MCP client (stdio + Streamable HTTP/SSE + OAuth 2.1 PKCE) with schema sanitization and TOFU SHA-256 pinning, plus the full plugin ecosystem (native + Claude Code compatibility + 9 lifecycle hooks + 4 built-in official packs).
- Bidirectional JSON-RPC v2 + Extension Host server (`--mode rpc`), native Agent Client Protocol v1 stdio server (`perturn acp`), shell completion generator, OTLP trace exporter, deterministic `eval`, and SHA-256 verified self-updater (`update --apply`).

## Reproducing Locally (PowerShell)

```powershell
cargo build --release -p perturn-cli
(Get-Item target\release\perturn.exe).Length
1..5 | ForEach-Object { (Measure-Command { .\target\release\perturn.exe --version | Out-Null }).TotalMilliseconds }
1..3 | ForEach-Object { (Measure-Command { .\target\release\perturn.exe doctor | Out-Null }).TotalMilliseconds }
```
