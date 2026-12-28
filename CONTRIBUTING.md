# Contributing to Perturn CLI

Contributions, bug reports, and plugins are welcome!

## Prerequisites

- Rust 1.88+ (`rustup toolchain install stable`) with `clippy` and `rustfmt`

## Local Verification

Before opening a pull request, please ensure all checks pass:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Guidelines

- Keep `unsafe_code = "deny"` intact across all workspace crates.
- All third-party dependencies must satisfy the permissive license allowlist in `deny.toml` (`cargo deny check`).
- Add unit tests for new behavior (use in-process mock servers and `ratatui::backend::TestBackend` so the test suite stays fast and offline).
- Never commit real credentials or secret-shaped static literals in tests; construct test tokens dynamically.
- Keep pull requests focused and describe how changes were verified.

## License

By contributing, you agree that your contributions will be licensed under the MIT License (see [LICENSE](LICENSE)).
