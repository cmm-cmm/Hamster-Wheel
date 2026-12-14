# Contributing to Hamster Wheel

Thank you for your interest in contributing to **Hamster Wheel**!

## Ways to Contribute

- **Report bugs** with a minimal `hamster.toml` and reproduction steps via [Bug Report](https://github.com/cmm-cmm/Hamster-Wheel/issues/new?template=bug_report.yml).
- **Propose improvements** via [Feature Request](https://github.com/cmm-cmm/Hamster-Wheel/issues/new?template=feature_request.yml) before writing large patches so scope and design align with the roadmap.
- **Improve documentation**, packaging scripts, or platform verification notes.
- **Submit pull requests** for bug fixes, tests, security hardening, or measured performance improvements.

> **Security vulnerabilities:** Please do **not** open a public issue. Follow [SECURITY.md](SECURITY.md) for private disclosure.

## Development Setup

### Prerequisites

- **Rust** stable toolchain (edition 2024 support) with `rustfmt` and `clippy`.
- **Windows:** MSVC Build Tools + Windows SDK (`x86_64-pc-windows-msvc`).
- **Linux:** `gcc` or `clang` plus standard build tools (`build-essential`).
- **Optional (for PHP worker / FastCGI tests):** local PHP **8.5.12 or later** NTS (`8.5.12-1+` on Windows) placed under the git-ignored `php/8.5/` directory (`php/8.5/php.exe` on Windows, or symlinked `php/8.5/php` and `php/8.5/php-cgi` on Linux).

### Core Commands

```sh
# Format check
cargo fmt --all -- --check

# Lint checks (default and all features)
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --all-features -- -D warnings

# Ensure profiling benchmarks compile and link
cargo bench --no-run --features profiling

# Default unit and integration tests
cargo test

# Ignored PHP / OS-specific tests (requires local PHP 8.5.12+)
cargo test -- --ignored

# Validate third-party license inventory (when Cargo.lock changes)
python3 packaging/third-party-licenses.py --check

# Dependency advisory audit
cargo audit --deny warnings
```

## Coding & Architecture Guidelines

- Follow default `rustfmt` formatting and standard Rust naming (`snake_case` modules/functions, `UpperCamelCase` types, `SCREAMING_SNAKE_CASE` constants).
- Keep the request hot path measurable: avoid synchronous I/O logging, unnecessary allocations, global locks, and per-request config parsing. Configuration is parsed, validated, and compiled once into an immutable `RuntimeConfig`.
- Operational output in `src/` must use `log_error!`, `log_warn!`, `log_info!`, and `log_debug!` rather than `println!` or `eprintln!` so a closed supervisor pipe cannot panic the server.
- Treat path traversal prevention, opened-handle containment, request bounds, invalid-host rejection, safe TLS defaults, and worker isolation as strict correctness requirements.
- Bug fixes require a regression test. Performance changes require comparable **release-build** benchmarks (`cargo build --release`) documenting machine, concurrency, request count, and medians across at least three runs. Never report debug-build results as performance data.
- Never commit certificates, private keys, `.env` files, local secrets, or PHP binaries.
- Update the relevant document under `doc/` when changing user-facing behavior or configuration keys.

## Pull Request Process

1. Fork the repository and create a focused branch from `dev` (or `main` for targeted documentation/hotfix PRs).
2. Keep commits concise with short imperative subjects (e.g., `http: reject malformed host header`).
3. Ensure `cargo fmt`, `cargo clippy` (default and `--all-features`), `cargo bench --no-run --features profiling`, and `cargo test` pass locally.
4. Fill out the pull request template with problem summary, approach, verification commands, and benchmark evidence if touching hot-path code.

## Code of Conduct & License

By contributing, you agree to abide by our [Code of Conduct](CODE_OF_CONDUCT.md) and confirm that your contributions are licensed under the [MIT License](LICENSE).
