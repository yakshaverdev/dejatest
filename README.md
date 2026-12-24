# dejatest

Skip test runs that already happened on identical code.

When multiple agents, reviewers, and git hooks run the same test suite on the same tree, `dejatest` caches results by git working-tree content so repeated runs skip execution.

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
Set up dejatest in this repo:
1. Check how tests run here and what env vars or gitignored files (like .env) they read.
2. Add a small .dejatest.toml at the repo root if needed (env, files, ignore, no_cache_exit_codes).
3. Wrap the test commands with `dejatest -- ...` (keeping them working when dejatest isn't installed), and add a short note in AGENTS.md / CLAUDE.md. Skip watch modes, stateful flags like --lf, and runs whose generated files are needed (coverage, JUnit).
4. Run the main test command with `DEJATEST_FRESH=1 DEJATEST_VERBOSE=1`, then again with `DEJATEST_VERBOSE=1`. Confirm the first stores and the second hits cache with the same exit code. Fix any stray dirty files if reported.
```

## Usage

```sh
dejatest -- uv run pytest
dejatest -- mix test
dejatest -- cargo test
```

On a miss, your command runs as normal. Hits print one line to stderr, replay stdout/stderr, and exit with the stored code:

```text
dejatest: cached (tree 3fa2c91, 4m ago, 41s, exit 0)
```

Flags and subcommands:

```sh
dejatest --fresh -- pytest            # force a rerun and replace the cached result
dejatest --verbose -- pytest          # show why a run was stored or skipped (incl. dirty files)
dejatest --scope backend -- pytest    # hash only specific paths (repeatable; include shared config/lockfiles)
dejatest stats                        # hit rate, time saved, and per-command runtimes
```

Env overrides (handy behind `make test` or `package.json` scripts): `DEJATEST_FRESH=1`, `DEJATEST_DISABLE=1`, `DEJATEST_VERBOSE=1`.

## Config

Optional `.dejatest.toml` at the repo root:

```toml
env = ["DB_URL", "REDIS_URL"]       # extra env vars in the cache key
files = [".env"]                    # gitignored files to hash into the key
ignore = ["docs/", "**/*.md"]       # repo-relative globs excluded from the tree hash
no_cache_exit_codes = [4]           # exit codes never cached (e.g. pytest usage error)
```

## How it works

- Hashes the working tree (tracked edits + untracked files) via a temporary git index without touching the real index, combined with the command, args, relative cwd, resolved executable, and common test env vars.
- Stores results in `<git-common-dir>/dejatest/`, so all worktrees share one cache (LRU-pruned at 500 entries / 256 MiB).
- Locks concurrent identical misses so one agent runs the suite and the rest wait for the result.
- Caches passes and failures. Interrupted runs, outputs over 16 MiB, and runs that dirty the tree are not stored.

## Limits

- Replays stdout/stderr and exit code only — does not recreate files a command wrote (build artifacts, coverage, JUnit).
- Captures output through pipes, so runners may disable color unless forced.
- Only tracks git-visible files, common test env vars, and configured `files` and `env`. Other gitignored files (`node_modules`, `.venv`), uncommitted submodule edits, external services, and clocks do not invalidate results.
- Sparse checkouts run uncached. Flaky failures stay cached until inputs change or you pass `--fresh`.

## License

[MIT](LICENSE) — Copyright (c) 2026 yakshaverdev
