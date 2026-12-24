# dejatest

Skip test runs that already happened on identical code.

In multi-agent workflows, a worker, a verifier, a reviewer, and a git hook often run the same suite on the same tree. `dejatest` caches test results by working-tree content so repeated runs skip test execution.

Like `go test` caching, for any test runner.

## Install

Requires Git 2.31+ (Linux and macOS).

Homebrew (macOS and Linux):

```sh
brew install yakshaverdev/tap/dejatest
```

Prebuilt binaries are attached to each [GitHub Release](https://github.com/yakshaverdev/dejatest/releases) (`aarch64`/`x86_64` for macOS and Linux) with `SHA256SUMS.txt`.

From source (requires Rust 1.89+):

```sh
cargo install --locked --git https://github.com/yakshaverdev/dejatest
```

> **Upgrading from 0.1.0:** PATH shims were removed in 0.2.0. Before upgrading, run `dejatest shim uninstall` and remove the `dejatest shim path` line from your shell profile. If you already upgraded, remove the shell profile line and delete `${XDG_DATA_HOME:-~/.local/share}/dejatest/shims` (or remove only the `dejatest`-owned symlinks if you used a custom `$DEJATEST_SHIM_DIR`).

## Set up with your coding agent

`dejatest` has no language-specific setup. Once the binary is installed, paste this into your coding agent to wire it into a repository:

```text
Configure dejatest for this repository:
1. Check how tests are run here (Makefile, justfile, package.json, pyproject.toml, mix.exs, CI) and what env vars or gitignored files (like .env) they read.
2. Add a minimal .dejatest.toml at the repo root if needed for extra `env`, gitignored `files`, `ignore` paths that no test reads (like docs/), or `no_cache_exit_codes` (e.g. [4] for pytest).
3. Wrap the repo's test entrypoints with `dejatest -- ...`, keeping them working where dejatest is not installed (fall back to the plain command, or install dejatest in CI). Only use `--scope <path>` if you include every input the tests read (shared libs, root config, lockfiles); if unsure, omit it. Add a short note in AGENTS.md / CLAUDE.md for ad-hoc runs, skipping watch/interactive modes, stateful flags like --lf, and commands whose output files are needed (coverage, JUnit).
4. Verify by running the main test command once with `DEJATEST_FRESH=1 DEJATEST_VERBOSE=1` and a second time with `DEJATEST_VERBOSE=1`: confirm the first prints `dejatest: stored`, the second prints `dejatest: cached`, and both exit with the expected code. If the first run reports `dirty tree: ...`, fix or gitignore any stray generated files that are not test inputs, and re-verify.
```

## Usage

Run a test command through `dejatest`:

```sh
dejatest -- uv run pytest
dejatest -- mix test
dejatest -- cargo test
```

On a miss, the command runs with no extra noise. On a hit, `dejatest` prints one header line to stderr, replays stdout and stderr on their original streams, and exits with the stored code:

```text
dejatest: cached (tree 3fa2c91, 4m ago, 41s, exit 0)
...
```

Narrow the working-tree hash to specific paths (relative to the current directory) in a monorepo:

```sh
dejatest --scope services/auth --scope libs/common --scope pyproject.toml --scope uv.lock -- uv run pytest services/auth
```

Force a real run and replace any stored result:

```sh
dejatest --fresh -- uv run pytest
```

Inspect why runs were stored or skipped (including changed paths when a run dirties the working tree):

```sh
dejatest --verbose -- uv run pytest
```

See hit rate, time saved, and per-command runtimes for the current repository:

```sh
dejatest stats
```

Environment overrides (useful when `dejatest` is wrapped inside a script or `Makefile`):

- `DEJATEST_FRESH=1` — same as `--fresh`.
- `DEJATEST_DISABLE=1` — bypass caching completely (takes precedence over `--fresh` and `DEJATEST_FRESH=1`, leaving any existing entry untouched).
- `DEJATEST_VERBOSE=1` — same as `-v` / `--verbose`.

## Configuration (`.dejatest.toml`)

Optional committed file at the repository root (paths in `files` and `ignore` are relative to the repo root). Every field is optional; unknown fields or invalid entries print a warning and run the command uncached instead of risking false hits.

```toml
# Extra environment variables hashed into the cache key (on top of built-ins)
env = ["DB_URL", "REDIS_URL"]

# Gitignored files whose contents and execute bits are hashed into the key
files = [".env"]

# Repo-root-relative git glob pathspecs excluded from the working-tree hash
# (`*` does not cross `/`; trailing `/` expands to `/**`)
ignore = ["docs/", "**/*.md"]

# Exit codes (0-255) that are never stored in the cache (e.g. pytest usage error)
no_cache_exit_codes = [4]
```

## How it works

- Computes a cache key from the working tree (tracked files, edits, and untracked files hashed via a temporary git index; the real index is never touched), optional `--scope` and `ignore` filters, configured `files` (contents and Unix execute bits), the command and raw arguments, the relative working directory, the resolved executable path (plus executable content when filters are active and the runner lives inside the repo), and key test environment variables (`MIX_ENV`, `MIX_TEST_PARTITION`, `NODE_ENV`, `CI`, `PYTEST_ADDOPTS`, `RUSTFLAGS`, etc., plus any configured `env`).
- Stores integrity-checked results (output, exit code, duration) inside the repository's shared git directory (`<git-common-dir>/dejatest/`), so all worktrees share one cache (evicting least-recently-used entries past 500 entries or 256 MiB).
- Locks per key stripe: if several agents start the same run at once, one executes it and the rest wait for the cached result.
- Caches both passes and failures (except exit codes listed in `no_cache_exit_codes`). Interrupted runs (`SIGINT`, `SIGTERM`, `SIGHUP`, `SIGKILL`), outputs exceeding 16 MiB, and runs whose inputs differ at the end of the run are not stored.

## Limits

- By default, the key covers the whole repository, so any tracked or untracked change is a miss. Files outside `--scope` or matched by `ignore` do not invalidate results; when using `--scope`, include every input the tests read (shared libraries, root config, lockfiles).
- A hit replays output and the exit code only; it does not recreate files the command wrote (such as build artifacts or coverage reports).
- Output is captured through pipes (including under `DEJATEST_DISABLE=1`), so runners that check `isatty` may omit color unless forced.
- Sparse-checkout worktrees and filtered trees that match zero files run uncached.
- `files` entries hash regular files, symlinks to regular files, missing files, and dangling symlinks (directories and special files are rejected), capped at 256 files, 16 MiB each, and 64 MiB total. `.dejatest.toml` is capped at 256 KiB, and filtered in-repo executables at 64 MiB.
- `ignore` filters entries after git stages files into the temporary index, so unreadable files or empty nested repositories under an ignored path still fall back to uncached, and edits to ignored files still create temporary git objects until `git gc`.
- A symlink inside a `--scope` directory that points outside the scope is hashed as the link target path, not the target's contents.
- `dejatest` only sees git-visible files (within any active filters) plus configured `files` and `env`. Changes to other gitignored files (`node_modules`, `.venv`, `deps`), uncommitted edits inside submodules or nested repositories, in-place toolchain upgrades outside the repo (same executable path), other environment variables, databases, the network, or the clock do not invalidate a cached result.
- Flaky results stay cached until inputs change or you pass `--fresh` (`DEJATEST_FRESH=1`).

## License

[MIT](LICENSE) — Copyright (c) 2026 yakshaverdev
