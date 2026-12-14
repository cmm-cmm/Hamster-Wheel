## Summary

<!-- Briefly explain the problem and approach. Link any related issues or docs/ADRs. -->

## Type of Change

- [ ] Bug fix (non-breaking change fixing an issue)
- [ ] New feature / enhancement
- [ ] Performance optimization (includes release-build benchmark evidence)
- [ ] Security hardening
- [ ] Documentation / packaging / CI

## Verification

<!-- List exact commands executed and their results. -->

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --all-targets -- -D warnings`
- [ ] `cargo clippy --all-targets --all-features -- -D warnings`
- [ ] `cargo bench --no-run --features profiling`
- [ ] `cargo test`
- [ ] Relevant `#[ignore]` / platform-specific suites (Windows / Linux / PHP) if affected
- [ ] `python3 packaging/third-party-licenses.py --check` & `cargo audit --deny warnings` (if `Cargo.lock` changed)

## Checklist

- [ ] Added regression test(s) for bug fixes or unit/integration tests for new behavior
- [ ] Updated relevant documentation in `doc/` and `CHANGELOG.md` (if user-facing)
- [ ] No secrets, certificates, private keys, or PHP binaries committed
- [ ] Hot-path changes include release-build benchmark evidence (machine, concurrency, requests, medians)
