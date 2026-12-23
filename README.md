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

Prebuilt binaries are also attached to each [GitHub Release](https://github.com/yakshaverdev/dejatest/releases) (`aarch64`/`x86_64` for macOS and Linux) with `SHA256SUMS.txt`.

From source (requires Rust 1.89+):

```sh
cargo install --locked --git https://github.com/yakshaverdev/dejatest
```

Or from a local checkout:

```sh
cargo install --locked --path .
```

## Usage

Run a test command through `dejatest`:

```sh
dejatest -- mix test
dejatest -- pytest
dejatest -- cargo test
```

On a miss, the command runs with no extra noise. On a hit, `dejatest` prints a single header line to stderr, replays stdout and stderr on their original streams, and exits with the stored code:

```text
dejatest: cached (tree 3fa2c91, 4m ago, 41s, exit 0)
...
```

Force a real run and replace the stored result:

```sh
dejatest --fresh -- mix test
```

See hit rate, time saved, and per-command runtimes for the current repository:

```sh
dejatest stats
```

### Transparent shims

Optional PATH shims intercept test commands (`mix`, `cargo`, `pytest`, `vitest`, `jest`, `rspec`, `npm`, `pnpm`, `bun`) without a wrapper. For `mix`, the shim also caches `mix credo` (except `credo diff`) and `mix precommit`. Other subcommands, watch modes (including bare `vitest`, which requires `vitest run` or `--run`), `npm`/`pnpm`/`bun` when stdin is a terminal, interactive debuggers, snapshot updates, and stateful incremental flags (`--stale`, `--failed`, `--lf`) go straight to the real binary. Companion `elixir` and `iex` shims strip the shim directory from `PATH` so `iex -S mix` and `elixir -S mix` work normally.

Install the shims and add the shim directory to your shell profile:

```sh
dejatest shim install
export PATH="$(dejatest shim path):$PATH"
```

Check or remove shims at any time:

```sh
dejatest shim status
dejatest shim uninstall
```

When running through a shim, set `DEJATEST_FRESH=1` to force a fresh run and replace the cached result, or `DEJATEST_DISABLE=1` to bypass caching for a single invocation.

## How it works

- Computes a cache key from the whole working tree (tracked files, edits, and untracked files hashed via a temporary git index; the real index is never touched), the command and raw arguments, the relative working directory, the resolved executable path, and key test environment variables (`MIX_ENV`, `MIX_TEST_PARTITION`, `NODE_ENV`, `CI`, `RUSTFLAGS`, etc.).
- Stores integrity-checked results (output, exit code, duration) inside the repository's shared git directory (`<git-common-dir>/dejatest/`), so all worktrees share one cache (evicting least-recently-used entries past 500 entries or 256 MiB).
- Locks per key: if several agents start the same run at once, one executes it and the rest wait for the cached result.
- Caches both passes and failures. Interrupted runs (`SIGINT`, `SIGTERM`, `SIGHUP`, `SIGKILL`), outputs exceeding 16 MiB, and runs that end on a different tree than they started on are not stored.

## Limits

- The key covers the whole repository, so any tracked or untracked change (including docs) is a miss. The gain comes from multi-agent handoffs, retries, and git hooks, not consecutive edits by a single agent.
- A hit replays output and the exit code only; it does not recreate files the command wrote (such as build artifacts or coverage reports).
- Runs that leave git-visible files changed after exiting are not cached.
- Output is captured through pipes, so runners that check `isatty` may omit color unless forced.
- Sparse-checkout worktrees run uncached.
- `dejatest` only sees what git sees. Changes to gitignored files (`.env`, `node_modules`, `deps`), uncommitted edits inside submodules or nested repositories, in-place toolchain upgrades (same executable path), other environment variables, databases, the network, or the clock do not invalidate a cached result.
- Flaky results stay cached until the code changes or you pass `--fresh` (`DEJATEST_FRESH=1` with shims).

## License

[MIT](LICENSE) — Copyright (c) 2026 yakshaverdev
