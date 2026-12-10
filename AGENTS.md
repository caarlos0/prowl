# AGENTS.md

## Validation

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo build
cargo test
```

Tests are offline (`tests/fixtures/` and `github::fake::client`).

Filter My merged PRs by the resolved default branch in the GitHub search,
before the result limit. Reviewed & merged has no base-branch filter.
