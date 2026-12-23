# dejatest

Skip test runs that already happened on identical code.

Status: under development. Not yet released.

In multi-agent workflows, a worker, a verifier, a reviewer, and a git hook often run the same suite on the same tree. `dejatest` caches test results by working-tree content so repeated runs skip test execution.

Like `go test` caching, for any test runner.

## Usage

Run a test command through `dejatest`:

```sh
dejatest -- mix test
dejatest -- pytest
dejatest -- cargo test
```

On a miss, the command runs with no extra noise. On a hit, `dejatest` prints a single header line to stderr, replays the stored output, and exits with the stored code:

```text
dejatest: cached (tree 3fa2c91, 4m ago, 41s, exit 0)
...
```

Force a real run and replace the stored result:

```sh
dejatest --fresh -- mix test
```

See hit rate and time saved:

```sh
dejatest stats
```

### Transparent shims

Optional PATH shims intercept test commands (`mix test`, `cargo test`, `pytest`, `vitest`, etc.) without a wrapper. Everything else (`mix phx.server`, `mix ecto.migrate`, watch modes) goes straight to the real binary.

## How it works

- Builds a cache key from the whole working tree (tracked files, edits, and untracked files hashed via a temporary git index; the real index is never touched), the command, the working directory, and relevant environment variables.
- Stores output, exit code, and duration inside the repository's shared git directory, so all worktrees share one cache.
- Locks per key: if five agents start the same run at once, one executes it and four wait for the result.
- Caches both passes and failures. Interrupted runs, and runs that end on a different tree than they started on, are not stored.

## Limits

- The key covers the whole repository, so any tracked or untracked change (including docs) is a miss. The gain comes from multi-agent handoffs, retries, and git hooks, not consecutive edits by a single agent.
- A hit replays output and the exit code only; it does not recreate files the command wrote.
- Tests that write files git does not ignore are never cached.
- `dejatest` only sees what git sees. Changes to gitignored files (`.env`, `node_modules`, `deps`), uncommitted edits inside submodules, toolchain versions, other environment variables, databases, the network, or the clock do not invalidate a cached result.
- Flaky results stay cached until the code changes or you pass `--fresh`.

## License

[MIT](LICENSE) — Copyright (c) 2026 yakshaverdev
