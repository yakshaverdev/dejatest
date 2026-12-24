# Setting up dejatest

Follow these steps to configure `dejatest` in this repository.

## 1. Check for an existing setup (or ask local-only vs shared)

First check whether `.dejatest.toml`, `<git-common-dir>/dejatest/config.toml`, or existing agent instructions already configure `dejatest`:

- **Already configured** — skip asking local-only vs shared (unless the user wants to switch modes) and run this audit checklist:
  1. Compare `env` in config against env vars tests currently read in code/CI (use `!NAME` or `!GLOB*` to exclude noisy vars matched by a wildcard).
  2. Check for new test suites or monorepo packages that need entries in `[scopes]` or agent notes.
  3. Run `dejatest explain [--scope ...] -- <cmd>` on each configured command to verify scopes and matched env vars, and run `dejatest explain` once **without `--scope`** to check repo-level `ignore` rules for `unmatched ignore:` warnings (scoped runs skip repo-wide ignore checks).
  4. Re-verify a real `stored` → `cached` hit on each command.
- **First-time setup** — before editing any files, ask the user which setup they want:
  - **Local-only** — touches zero tracked files (best for shared team or open-source repos where only you use `dejatest`).
  - **Shared repo** — commits `.dejatest.toml` and wraps the repo's test entrypoints for everyone.

## 2. Inspect the repository

Check how tests are run here (`Makefile`, `justfile`, `package.json`, `pyproject.toml`, `mix.exs`, CI workflows) and note:

- The main test commands (and any wrapper scripts or pre-commit hooks).
- Environment variables tests depend on (beyond built-ins like `CI`, `MIX_ENV`, `MIX_TEST_PARTITION`, `NODE_ENV`, `PYTEST_ADDOPTS`, `RUSTFLAGS`).
- Gitignored regular files tests read (such as `.env` or local test configs).
- Non-code paths that **no test reads** (verify before ignoring — some repos read `docs/` fixtures in tests).

## 3. Add config (only if needed)

Zero config is required if the defaults already work. If you need custom inputs, create a small TOML file:

- **Local-only:** `<git-common-dir>/dejatest/config.toml` (find `<git-common-dir>` via `git rev-parse --git-common-dir`; shared across all worktrees and invisible to git).
- **Shared repo:** `.dejatest.toml` at the repository root.
- **Merging & migrating local → shared:** if both files exist, lists (`env`, `files`, `ignore`, `[scopes]`) are merged as unions and the shorter `max_age` wins. When moving from local-only to shared, commit `.dejatest.toml` first and do **not** delete `<git-common-dir>/dejatest/config.toml` until other active worktrees have `.dejatest.toml` checked out.

Supported fields (all optional):

```toml
env = ["DB_URL", "APP_*", "!APP_LOCK"] # extra env vars or `*` globs (`!` excludes)
files = [".env"]                       # repo-relative gitignored regular files (not directories)
ignore = ["docs/", "!docs/fixtures/"]  # repo-relative globs excluded (`!` re-includes)
max_age = "24h"                        # optional expiry (s, m, h, d) for date-sensitive tests

[scopes] # keep `[scopes]` last; entries are literal repo-relative paths (not globs)
backend = ["backend/", "shared/", "pyproject.toml", "uv.lock"] # named scope for `--scope @backend`
```

## 4. Wire up test commands

- **Local-only:** put a brief note in a repo-specific, gitignored local agent instruction file (for example `CLAUDE.local.md`, and add it to `.git/info/exclude` so git ignores it without modifying `.gitignore`) telling agents to run tests through `dejatest -- ...`. Note that gitignored local instruction files are per-worktree and won't automatically carry over to new worktrees or other agents.
- **Shared repo:** wrap the repo's test entrypoints with a fallback when `dejatest` is not installed (for example `if command -v dejatest >/dev/null 2>&1; then dejatest -- <cmd>; else <cmd>; fi`, never `dejatest -- <cmd> || <cmd>`), and add a brief note in `AGENTS.md` / `CLAUDE.md` for ad-hoc test runs.

Guidelines:

- Do not double-wrap an entrypoint that already calls `dejatest`.
- Only use `--scope <path>` or named `[scopes]` (`--scope @name`) if you include **every** input the tests read (shared libraries, root config, lockfiles). In monorepos, prefer defining named `[scopes]` in config so callers only pass `--scope @name`. If unsure, omit `--scope`.
- Keep env vars consistent between ad-hoc runs and wrapper scripts (for example `MIX_ENV=test`) so they share cache entries.
- Do not wrap watch/interactive modes, stateful flags like `--lf`, or runs whose written files are needed afterwards (coverage reports, JUnit XML, build artifacts).
- `dejatest` only sees git-visible files plus configured `files` and `env` — not live external services/APIs, clocks, git commit history or branch names, uncommitted submodule edits, or gitignored dependency folders (`node_modules`, `.venv`). Skip caching suites whose results depend on those (or use `max_age` where appropriate).
- `dejatest` caches passing runs (exit 0) only; failures are never stored.

## 5. Verify a real cache hit

Run the test command twice:

- If you wrapped a shared entrypoint (such as `make test`), invoke that entrypoint **directly** (do not prefix it with `dejatest --`):
  ```sh
  DEJATEST_FRESH=1 DEJATEST_VERBOSE=1 <entrypoint>
  DEJATEST_VERBOSE=1 <entrypoint>
  ```
- For an unwrapped / ad-hoc command:
  ```sh
  DEJATEST_FRESH=1 DEJATEST_VERBOSE=1 dejatest -- <test command>
  DEJATEST_VERBOSE=1 dejatest -- <test command>
  ```

Confirm:

1. The first run passes and prints `dejatest: stored (...)`.
2. The second run prints `dejatest: cached (...)` at the end of output and skips execution.
3. The printed `env` / `cwd` / `scope` context matches how agents and scripts will run it (and no unexpected `missing files:` or `unmatched ignore:` warnings appear). You can also inspect any command without running it via `dejatest explain [--scope ...] -- <cmd>`.
4. If the first run reports `dirty tree: ...`, inspect the listed paths: prevent commands from rewriting tracked files (such as lockfiles), or ignore stray generated files that are not test inputs, then re-verify.
5. On a first-time setup only, you can optionally run `dejatest stats --reset` afterwards so setup probe runs do not skew repository stats (do not reset when auditing an existing setup).
