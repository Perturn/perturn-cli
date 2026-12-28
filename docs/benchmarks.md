# Performance Benchmarks

Measured on Windows (`x86_64-pc-windows-msvc`) using the stripped thin-LTO release binary (`cargo build --release -p perturn-cli`, `lto = "thin"`, `codegen-units = 1`, `strip = true`, `panic = "abort"`).

## Measured `perturn-cli` Metrics

| Metric | `perturn-cli` (Rust, Measured) | Legacy `@perturn/harness` (Bun + `pi` Baseline) |
| --- | --- | --- |
| Distributable size | **12.7 MiB** (`13,332,992` bytes, single binary) | ~95–130 MiB (Bun runtime + `node_modules` + WASM) |
| External runtime required | **None** (native binary, bundled SQLite + `rustls` + `resvg`) | Bun / Node.js runtime |
| Cold start (`--version`, 5-run median) | **19.9 ms** | ~180–350 ms |
| Cold start (`--help`, 5-run median) | **21.8 ms** | ~200–400 ms |
| `perturn doctor` (config + DPAPI store check, 3-run median) | **31.5 ms** | ~400–700 ms |
| Subagent execution model | In-process Tokio tasks (~1–2 MB delta per subagent) | Child OS processes / worker isolates (~40–80 MB each) |
| Workspace search (`grep` / `glob`) | In-process `ignore` + `grep-searcher` (ripgrep core) | Spawns external `rg` subprocess per call |
| Image + SVG rasterization | Native `image` + `resvg` (zero WASM shim) | `photon` WASM + Node/Bun polyfills |

## What Is Included Inside the 12.7 MiB Binary

- 4 native streaming LLM wire adapters (OpenAI Chat, Anthropic Messages, OpenAI Responses, Google Gemini Native) over `reqwest` + `rustls`.
- Bundled SQLite 3 (`rusqlite`) with WAL session trees, compaction checkpoints, and legacy `pi` JSONL importer.
- Full `ratatui` TUI with `syntect` syntax highlighting, native Unicode graph rendering, `image` + `resvg` SVG rasterizer, and clipboard/mouse selection.
- Native MCP client (stdio + Streamable HTTP/SSE) with schema sanitization and TOFU SHA-256 pinning.
- Bidirectional JSON-RPC v2 + Extension Host server (`--mode rpc`).

## Reproducing Locally (PowerShell)

```powershell
cargo build --release -p perturn-cli
(Get-Item target\release\perturn.exe).Length
1..5 | ForEach-Object { (Measure-Command { .\target\release\perturn.exe --version | Out-Null }).TotalMilliseconds }
1..3 | ForEach-Object { (Measure-Command { .\target\release\perturn.exe doctor | Out-Null }).TotalMilliseconds }
```
