# dejatest

[![CI](https://img.shields.io/github/actions/workflow/status/yakshaverdev/dejatest/ci.yml?branch=main&label=CI)](https://github.com/yakshaverdev/dejatest/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/yakshaverdev/dejatest?color=blue)](https://github.com/yakshaverdev/dejatest/releases)
[![License: MIT](https://img.shields.io/github/license/yakshaverdev/dejatest?color=orange)](LICENSE)
[![Rust 1.89+](https://img.shields.io/badge/rust-1.89%2B-dea584?logo=rust&logoColor=white)](Cargo.toml)
[![Platform: macOS | Linux](https://img.shields.io/badge/platform-macOS%20%7C%20Linux-7c3aed)](#install)

> *"AI runs tests, they said. AI runs tests a bazillion times, they never said."*

Skip test runs that already happened on identical code.

When multiple agents, reviewers, and git hooks run the same test suite on the same tree, `dejatest` caches passing results by git working-tree content so repeated runs skip execution.

Like `go test` caching, for any test runner.

## Install

Requires Git 2.31+ (macOS and Linux).

```sh
brew install yakshaverdev/tap/dejatest
```

Prebuilt binaries are on [GitHub Releases](https://github.com/yakshaverdev/dejatest/releases), or build from source with Rust 1.89+:

```sh
cargo install --locked --git https://github.com/yakshaverdev/dejatest
```

## Setup

Paste this into your coding agent:

```text
Run `dejatest setup` and follow its instructions to set up dejatest in this repo.
```

## Usage

```sh
dejatest -- uv run pytest
dejatest -- mix test
dejatest -- cargo test
```

On a miss, your command runs as normal. Hits replay stdout/stderr, print one line to stderr at the end, and exit 0:

```text
dejatest: cached (tree 3fa2c91, 4m ago, 41s, exit 0)
```

Flags and subcommands:

```sh
dejatest --fresh -- pytest            # force a rerun and replace the cached result
dejatest --verbose -- pytest          # explain misses and show key context (cwd, scope, env)
dejatest --scope @backend -- pytest   # hash only paths in a named scope or literal path (repeatable)
dejatest explain -- pytest            # dry-run: show hit/miss, key inputs, and config warnings
dejatest stats [--reset]              # hit rate, time saved, and per-command runtimes
dejatest setup                        # print agent setup instructions
```

Env overrides (handy behind `make test` or `package.json` scripts): `DEJATEST_FRESH=1`, `DEJATEST_DISABLE=1`, `DEJATEST_VERBOSE=1`.

## Config

Optional `.dejatest.toml` at the repo root, or personal `<git-common-dir>/dejatest/config.toml` (shared across worktrees, invisible to git; if both exist, lists are merged and the shorter `max_age` wins):

```toml
env = ["DB_URL", "DATASETS_*", "!DATASETS_LOCK"] # extra env vars or `*` globs (`!` excludes)
files = [".env"]                    # gitignored files to hash into the key
ignore = ["docs/", "**/*.md"]       # repo-relative globs excluded (`!` exceptions always win, never un-ignore .gitignore)
max_age = "24h"                     # optional expiry (s, m, h, d)

[scopes] # keep `[scopes]` last; entries are literal repo-relative paths (not globs)
backend = ["backend/", "shared/", "pyproject.toml", "uv.lock"]  # invoke via `--scope @backend`
```

## How it works

- Hashes the working tree (tracked edits + untracked files) via a temporary git index without touching the real index, combined with the command, args, relative cwd, resolved executable, and common test env vars.
- Stores results in `<git-common-dir>/dejatest/`, so all worktrees share one cache (LRU-pruned at 500 entries / 256 MiB).
- Locks concurrent identical misses so one agent runs the suite and the rest reuse the result if it passes.
- Caches passing runs (exit 0) only. Failures, interrupted runs, outputs over 16 MiB, and runs that change cache inputs are never stored.

## Limits

- Replays output only — does not recreate files a command wrote (build artifacts, coverage, JUnit).
- Captures output through pipes, so runners may disable color unless forced.
- Only tracks git-visible files, common test env vars, and configured `files` and `env`. Other gitignored files (`node_modules`, `.venv`), git commit history/branch names, toolchain updates behind version-manager proxies (`rustup`, `mise`), uncommitted submodule edits, external services, and clocks do not invalidate results.
- Sparse checkouts run uncached. Flaky passes stay cached until inputs change, `max_age` expires, or you pass `--fresh`.

## License

[MIT](LICENSE) — Copyright (c) 2026 yakshaverdev
