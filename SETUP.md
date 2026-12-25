# Setting up dejatest

Follow these steps to configure `dejatest` in this repository.

## 1. Check for an existing setup (or ask local-only vs shared)

First check whether `.dejatest.toml`, `<git-common-dir>/dejatest/config.toml`, or existing agent instructions already configure `dejatest`:

- **Already configured** — skip asking local-only vs shared (unless the user wants to switch modes) and run this audit checklist:
  1. Compare `env` in config against env vars tests currently read in code/CI (use `!NAME` or `!GLOB*` to exclude noisy vars matched by a wildcard).
  2. Check for new test suites, monorepo packages, uncacheable scripts (`cache = false`), or local-only suites (`remote = false` when `[remote]` is configured) that need `[[rules]]`. Older `[scopes]` tables make the config invalid (all runs become uncached and `explain` exits 1) — move them to `[[rules]]` and remove `--scope @name` from scripts, hooks, and agent notes.
  3. Run `dejatest explain [--scope ...] -- <cmd>` (from the same directory and with the same env vars and `--scope` flags callers use) on each configured command to verify matched rules, scopes, env vars, and remote target (when present; `explain` makes no remote cache requests).
  4. Re-verify a real `stored` → `cached` hit on each cacheable command.
- **First-time setup** — before editing any files, ask the user which setup they want:
  - **Local-only** — touches zero tracked files (best for shared team or open-source repos where only you use `dejatest`).
  - **Shared repo** — commits `.dejatest.toml` and wraps the repo's test entrypoints for everyone.

## 2. Inspect the repository

Check how tests are run here (`Makefile`, `justfile`, `package.json`, `pyproject.toml`, `mix.exs`, CI workflows) and note:

- The main test commands (and any wrapper scripts or pre-commit hooks).
- Monorepo or polyglot boundaries (e.g. backend vs frontend packages that do not depend on each other).
- Suites that must **never** be cached (E2E against live services, network/flaky scripts, stateful commands) vs date-sensitive suites that only need `max_age`.
- Environment variables tests depend on (beyond built-ins like `CI`, `MIX_ENV`, `MIX_TEST_PARTITION`, `NODE_ENV`, `PYTEST_ADDOPTS`, `RUSTFLAGS`).
- Gitignored regular files tests read (such as `.env` or local test configs).
- Non-code paths that **no test reads** (verify before ignoring — some repos read `docs/` fixtures in tests).

## 3. Add config (only if needed)

Zero config is required if the defaults already work. If you need custom inputs or per-suite rules, create a small TOML file:

- **Local-only:** `<git-common-dir>/dejatest/config.toml` (find `<git-common-dir>` via `git rev-parse --git-common-dir`; shared across all worktrees and invisible to git).
- **Shared repo:** `.dejatest.toml` at the repository root.
- **Merging & migrating local → shared:** if both files exist, lists (`env`, `files`, `ignore`) and `[[rules]]` are merged, the shorter `max_age` wins, and local `[remote]` fields override repo `[remote]` fields. When moving from local-only to shared, commit `.dejatest.toml` first and do **not** delete `<git-common-dir>/dejatest/config.toml` until other active worktrees have `.dejatest.toml` checked out.

Supported fields (all optional):

```toml
env = ["DB_URL", "APP_*", "!APP_LOCK"] # extra env vars or `*` globs (`!` excludes)
files = [".env"]                       # repo-relative gitignored regular files (not directories)
ignore = ["docs/", "!docs/fixtures/"]  # repo-relative globs excluded (`!` re-includes)
max_age = "24h"                        # optional expiry (s, m, h, d) for date-sensitive tests

# Optional S3 / Cloudflare R2 remote cache (omit unless sharing across machines/CI).
# Never put credentials in TOML — set DEJATEST_S3_ACCESS_KEY_ID and
# DEJATEST_S3_SECRET_ACCESS_KEY (plus optional DEJATEST_S3_SESSION_TOKEN and
# DEJATEST_REMOTE_SIGNING_KEY) in the environment.
# [remote]
# url = "s3://my-bucket/dejatest"
# endpoint = "https://<account>.r2.cloudflarestorage.com"  # R2/S3-compatible endpoint; omit for AWS S3
# region = "auto"                      # default: `auto` with endpoint, `us-east-1` on AWS S3 (set AWS bucket region when omitting `endpoint`)
# mode = "read-write"                  # `read-write` (default) or `read`
# tag = "rust-1.89"                    # optional toolchain/image tag

# Keep `[remote]` and `[[rules]]` after top-level keys. Match by `cwd` (literal
# repo-relative dir prefix, no `*`), `command` (argv prefix with `*` globs), or both.
# Rules accept `env`, `files`, `ignore`, `scope` (repo-relative literal paths),
# `max_age`, `cache`, and `remote`. All matching rules merge onto globals; shortest
# `max_age` wins, `cache = false` always disables caching (even under `--fresh`),
# and `remote = false` keeps local caching while skipping remote fetch/upload.
[[rules]]
command = ["mix", "test"]
ignore = ["web/"]                      # prefer per-rule `ignore` over allowlist `scope`
env = ["ERL_*"]

[[rules]]
cwd = "services/api"
ignore = ["services/worker/"]
files = ["services/api/.env"]

[[rules]]
command = ["./scripts/e2e*"]           # bare (`pytest`), relative (`./run.sh`, `dir/cmd`), and absolute (`/bin/cmd`) match separately
cache = false
```

Rule guidelines:

- **Prefer per-rule `ignore` over `scope`** in monorepos and polyglot repos: excluding sibling apps (`ignore = ["web/"]`) keeps root config files, lockfiles, and shared scripts hashed automatically. Only use rule `scope` (repo-relative) or CLI `--scope` (cwd-relative, overrides rule `scope`) when you are certain every input is listed; symlinks inside a scoped directory that point outside the scope are hashed as links only.
- **Match how commands are actually invoked:** `command` matches starting at argv[0] (so `["pytest"]` does not match `uv run pytest`, and `["./scripts/e2e*"]` does not match `sh scripts/e2e.sh`). Bare names (`pytest`, `*`), relative paths (`./run.sh`, `dir/cmd`), and absolute paths (`/bin/cmd`) match separately. `cwd` matches that literal directory and its subdirectories (not symlinks).
- **Precedence:** exact `env` names in a matching rule override top-level `!` exclusions; `ignore` `!` exceptions re-include paths ignored globally or by another rule, but cannot restore `.gitignore`d files or paths excluded by `scope`.

## 4. Wire up test commands

- **Local-only:** put a brief note in a repo-specific, gitignored local agent instruction file (for example `CLAUDE.local.md`, and add it to `.git/info/exclude` so git ignores it without modifying `.gitignore`) telling agents to run tests through `dejatest -- ...`. Note that gitignored local instruction files are per-worktree and won't automatically carry over to new worktrees or other agents.
- **Shared repo:** wrap the repo's test entrypoints with a fallback when `dejatest` is not installed (for example `if command -v dejatest >/dev/null 2>&1; then dejatest -- <cmd>; else <cmd>; fi`, never `dejatest -- <cmd> || <cmd>`), and add a brief note in `AGENTS.md` / `CLAUDE.md` for ad-hoc test runs.

Guidelines:

- Do not double-wrap an entrypoint that already calls `dejatest`.
- Keep env vars consistent between ad-hoc runs and wrapper scripts (for example `MIX_ENV=test`) so they share cache entries.
- Do not wrap watch/interactive modes, stateful flags like `--lf`, or runs whose written files are needed afterwards (coverage reports, JUnit XML, build artifacts). For uncacheable commands that an agent might still pass to `dejatest`, add a `[[rules]]` entry with `cache = false` (or `remote = false` for suites safe to cache locally but not across machines).
- When configuring `[remote]`, never put credentials in TOML; pass `DEJATEST_S3_ACCESS_KEY_ID`, `DEJATEST_S3_SECRET_ACCESS_KEY` (and optional `DEJATEST_S3_SESSION_TOKEN` / `DEJATEST_REMOTE_SIGNING_KEY`) via environment variables. Give untrusted PR jobs read-only bucket credentials or none (`DEJATEST_REMOTE_MODE=read` alone does not protect write credentials) and do not expose `DEJATEST_REMOTE_SIGNING_KEY`. Set `tag` if machines on the same OS/arch differ in toolchain or container image, and add `env = ["!CI"]` (globally or on a rule) only for commands whose behavior does not depend on `CI` when sharing hits between CI and dev machines.
- `dejatest` only sees git-visible files plus configured `files` and `env` — not live external services/APIs, clocks, git commit history or branch names, uncommitted submodule edits, or gitignored dependency folders (`node_modules`, `.venv`). Skip caching suites whose results depend on those (or use `max_age` for date-sensitive tests).
- `dejatest` caches passing runs (exit 0) only; failures are never stored.

## 5. Verify a real cache hit

First inspect each configured command with `dejatest explain [--scope ...] -- <cmd>` (for a wrapped entrypoint, inspect the inner command from the same directory and with the same env vars; `explain` makes no remote cache requests and reports local hit/miss only): confirm `Rules`, `Scope`, `Remote` (when present), and `Env` for cacheable commands, and `Status: uncached (disabled by rule: ...)` for `cache = false` commands.

Then run each cacheable test command twice:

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
3. The printed `env` / `cwd` / `scope` / `rule` context matches how agents and scripts will run it (and no unexpected `missing files:` warnings appear).
4. If the first run reports `dirty tree: ...`, inspect the listed paths: prevent commands from rewriting tracked files (such as lockfiles), or ignore stray generated files that are not test inputs, then re-verify.
5. On a first-time setup only, you can optionally run `dejatest stats --reset` afterwards so setup probe runs do not skew repository stats (do not reset when auditing an existing setup).
