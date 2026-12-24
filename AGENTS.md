# Agents

Run checks and tests through `dejatest` when installed so repeated runs on the same tree reuse cached passing results:

```sh
dejatest -- cargo fmt --all -- --check
dejatest -- cargo clippy --locked --all-targets --all-features -- -D warnings
dejatest -- cargo test --locked
```

Skip `dejatest` for commands whose written build artifacts are needed afterwards (such as `cargo build` or `cargo install`).
