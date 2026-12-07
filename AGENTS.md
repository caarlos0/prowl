# AGENTS.md

## Validation

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo build
cargo test
```

Tests are offline (`tests/fixtures/` and `github::fake::client`).
