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
dejatest --verbose -- pytest          # explain misses and show key context (cwd, scope, rules, env)
dejatest --scope backend -- pytest    # hash only cwd-relative path(s) (repeatable; overrides rule `scope`)
dejatest explain [--scope ...] -- pytest  # dry-run (no remote cache requests): show local hit/miss, matched rules, key inputs, and remote target
dejatest stats [--reset]              # hit rate, time saved, and per-command runtimes
dejatest setup                        # print agent setup instructions
```

Env overrides (handy behind `make test` or `package.json` scripts): `DEJATEST_FRESH=1`, `DEJATEST_DISABLE=1`, `DEJATEST_VERBOSE=1`.

## Config

Optional `.dejatest.toml` at the repo root, or personal `<git-common-dir>/dejatest/config.toml` (shared across worktrees, invisible to git; if both exist, lists and rules are merged, the shorter `max_age` wins, and local `[remote]` fields override repo `[remote]` fields):

```toml
env = ["DB_URL", "DATASETS_*", "!DATASETS_LOCK"] # extra env vars or `*` globs (`!` excludes)
files = [".env"]                    # gitignored files to hash into the key
ignore = ["docs/", "**/*.md"]       # repo-relative globs excluded (`!` exceptions win inside active scope, never un-ignore .gitignore)
max_age = "24h"                     # optional expiry (s, m, h, d)

# Keep `[remote]` and `[[rules]]` after top-level keys.
# Rules match by `cwd` (literal repo-relative dir prefix), `command` (argv prefix
# with `*` globs), or both. Rules accept `env`, `files`, `ignore`, `scope`
# (repo-relative literal paths), `max_age`, `cache`, and `remote`.
# All matching rules merge onto globals: lists union, shortest `max_age` wins,
# exact rule `env` beats global `!`, `cache = false` wins even under `--fresh`,
# and `remote = false` keeps local caching while skipping remote fetch/upload.
[[rules]]
command = ["mix", "test"]
ignore = ["web/", "mobile/"]        # narrow by excluding sibling apps; root configs stay hashed
env = ["ERL_*"]

[[rules]]
cwd = "services/api"                # matches `services/api/` and its subdirectories
ignore = ["services/worker/"]
files = ["services/api/.env"]

[[rules]]
command = ["./scripts/e2e*"]        # bare vs relative (`./` or `dir/cmd`) vs absolute `/...` match separately
cache = false                       # never cache this command
```

## Remote cache (S3 / R2)

Optional S3 or Cloudflare R2 remote cache so CI runners and dev machines on the same OS and architecture share passing runs. Local cache is always checked first, remote hits write through locally (`dejatest: cached (remote, tree ...)`), and any network, auth, or verification error fails open to running locally.

```toml
[remote]
url = "s3://my-bucket/dejatest"                          # bucket and optional prefix
endpoint = "https://<account>.r2.cloudflarestorage.com"  # R2/S3-compatible endpoint; omit for AWS S3
region = "auto"                                          # default: `auto` with endpoint, `us-east-1` on AWS S3 (set AWS bucket region when omitting `endpoint`)
mode = "read-write"                                      # `read-write` (default) or `read`
tag = "rust-1.89"                                        # optional toolchain/image tag (isolates remote and local keys)
```

Credentials are **environment variables only** (rejected in TOML by the config parser):

- `DEJATEST_S3_ACCESS_KEY_ID` and `DEJATEST_S3_SECRET_ACCESS_KEY` — required together; if unset or empty (`""`, e.g. on fork PRs), `dejatest` silently runs local-only.
- `DEJATEST_S3_SESSION_TOKEN` — optional temporary session token (STS/OIDC).
- `DEJATEST_REMOTE_SIGNING_KEY` — optional symmetric HMAC-SHA256 key to sign uploads and reject unsigned, tampered, or key-swapped objects on download. Without it, downloads are verified by SHA-256 and tree-hash integrity only.
- Config overrides: `DEJATEST_REMOTE_URL`, `DEJATEST_S3_ENDPOINT`, `DEJATEST_S3_REGION`, `DEJATEST_REMOTE_MODE`, `DEJATEST_REMOTE_TAG`.
- Local `config.toml` overrides: setting `url` replaces both repo bucket and prefix; a repo `endpoint` cannot be cleared with `""` (override via `DEJATEST_S3_ENDPOINT` or a different `endpoint`).

Example GitHub Actions step for trusted branches (assumes a committed `[remote]` table or `DEJATEST_REMOTE_URL`):

```yaml
- run: dejatest -- cargo test --locked
  env:
    DEJATEST_S3_ACCESS_KEY_ID: ${{ secrets.DEJATEST_S3_ACCESS_KEY_ID }}
    DEJATEST_S3_SECRET_ACCESS_KEY: ${{ secrets.DEJATEST_S3_SECRET_ACCESS_KEY }}
    DEJATEST_REMOTE_SIGNING_KEY: ${{ secrets.DEJATEST_REMOTE_SIGNING_KEY }}
    DEJATEST_REMOTE_MODE: ${{ github.ref == 'refs/heads/main' && 'read-write' || 'read' }}
```

For untrusted PR jobs, use separate read-only bucket credentials (or none) and do not expose `DEJATEST_REMOTE_SIGNING_KEY`.

Notes:

- **Platform & toolchain isolation:** remote keys always include `<os>-<arch>` (such as `linux-x86_64`, `macos-aarch64`), so macOS and Linux never share entries. External executables outside the repo (including external virtualenvs) match by canonical basename — set `tag` when machines differ in toolchain, libc, or container image.
- **Sharing between dev machines and CI:** `CI` is hashed by default. Add `env = ["!CI"]` (globally or on a rule) only for commands whose behavior does not depend on `CI`.
- **Permissions:** S3 needs `s3:GetObject` (plus `s3:PutObject` for `read-write`; without `s3:ListBucket`, missing objects return HTTP 403 and fail open cleanly).
- **Security:** `dejatest` strips `DEJATEST_S3_ACCESS_KEY_ID`, `DEJATEST_S3_SECRET_ACCESS_KEY`, `DEJATEST_S3_SESSION_TOKEN`, and `DEJATEST_REMOTE_SIGNING_KEY` from spawned child processes as hygiene, not an OS sandbox. Set `DEJATEST_REMOTE_SIGNING_KEY` if others can write to the bucket; anyone who holds the key can sign entries, so do not give it to untrusted jobs.

## How it works

- Hashes the working tree (tracked edits + untracked files) via a temporary git index without touching the real index, combined with the command, args, relative cwd, resolved executable, and common test env vars.
- Stores results in `<git-common-dir>/dejatest/`, so all worktrees share one cache (LRU-pruned at 500 entries / 256 MiB). When `[remote]` is configured and credentials are set, misses check the remote bucket under the lock, write hits through locally, and upload clean passes after releasing the local lock.
- Locks concurrent identical misses so one agent runs the suite and the rest reuse the result if it passes.
- Caches passing runs (exit 0) only. Failures, interrupted runs, outputs over 16 MiB, and runs that change cache inputs are never stored; failed, dirty, or truncated runs invalidate the key locally so older remote entries cannot resurrect them.

## Limits

- Replays output only — does not recreate files a command wrote (build artifacts, coverage, JUnit).
- Captures output through pipes, so runners may disable color unless forced.
- Only tracks git-visible files, common test env vars, and configured `files` and `env`. Other gitignored files (`node_modules`, `.venv`), targets of symlinks inside a scoped directory that point outside the scope, git commit history/branch names, toolchain updates behind version-manager proxies (`rustup`, `mise`), uncommitted submodule edits, external services, and clocks do not invalidate results.
- Invoking a gitignored in-repo executable directly is tracked: unfiltered runs hash it up to 1 MiB (larger files use size, mtime, ctime, and inode locally, and hash up to 64 MiB for remote keys, skipping remote above 64 MiB). Runs with `ignore` or `scope` hash any in-repo executable up to 64 MiB (running uncached above 64 MiB). Hard-linking or restoring a stat-tracked executable changes its ctime/inode and causes a safe local miss.
- Sparse checkouts run uncached. Scopes that traverse external ancestor symlinks skip remote caching. Flaky passes stay cached until inputs change, `max_age` expires, or you pass `--fresh`.

## License

[MIT](LICENSE) — Copyright (c) 2026 yakshaverdev
