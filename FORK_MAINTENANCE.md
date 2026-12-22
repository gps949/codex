# Fork maintenance guide (multi-account Codex)

This fork adds a native multi-account pool (automatic, in-session switching
between several ChatGPT subscriptions) on top of `openai/codex`. This document
describes how to keep the fork in sync with upstream and how to cut releases.

## Branch model

- `main` — pristine mirror of `upstream/main`. Never commit fork code here.
  Update with `git fetch upstream && git merge --ff-only upstream/main`.
- `feature/native-multi-account` — the fork's integration branch. All fork
  functionality lives here, merged with an upstream stable tag.
- `sync/rust-vX.Y.Z` — short-lived branches produced by merging a new upstream stable tag
  into the integration branch, merged back after tests.

The fork's diff is intentionally mostly _additive_ (new modules such as
`login/src/account_pool.rs`, `core/src/failover*.rs`). The files that modify
upstream code — the "contact surface" — are derived from the baseline diff by
`.github/workflows/upstream-sync-check.yml`; conflicts concentrate in
`core/src/session/turn.rs`.

## Sync cadence and procedure

Upstream ships a stable release roughly every 3–4 days and alphas daily.
**Track stable tags (`rust-vX.Y.Z`), not `main`, and sync about once a week.**
Skip alphas unless one carries a fix you need.

### CI on the fork

The inherited upstream CI largely requires self-hosted runner groups, paid
larger macOS runners, BuildBuddy secrets, or bot tokens that only exist in
`openai/codex`. Treat `fork-ci` (rustfmt, clippy `-D warnings` on fork-touched
crates, targeted multi-account tests, codespell, cargo-shear, Prettier) as
this fork's gate.

Note on granularity: `bazel`, `rust-ci`, `sdk`, `repo-checks`, `codespell`,
`cargo-deny`, and `blob-size-policy` are _reusable_ workflows invoked from
inside `blocking-ci` (`on: workflow_call`), so they never appear as separate
entries in the Actions list and cannot be disabled individually — **disabling
`blocking-ci` turns all of them off at once**. GitHub also only registers a
workflow in the Actions list after its trigger has fired at least once, so
never-triggered upstream workflows (issue bots, release pipelines) stay
invisible until something fires them.

Once the fork's integration branch is the default branch, GitHub registers
every workflow file on it. Only self-triggering ones need disabling; the
`workflow_call`-only helpers (Bazel, Codespell, cargo-deny, blob-size-policy,
repo-checks, rust-ci, rust-ci-full-nextest-platform, sdk,
python-runtime-build, publish-r2-release, rust-release-windows,
rust-release-argument-comment-lint) can never run on their own because their
only caller, `blocking-ci`, is disabled.

Disable list (Actions → select workflow → “···” → “Disable workflow”):

- `blocking-ci`, `v8-canary`, `CLA Assistant`
- `postmerge-ci`, `rust-ci-full` — push-triggered heavy CI
- `rust-release`, `rust-release-zsh`, `rusty-v8-release`,
  `python-sdk-release` — tag/push-triggered upstream release pipelines
  (replaced by `fork-release`)
- `rust-release-prepare`, `Close stale contributor PRs` — scheduled
- `Issue Deduplicator`, `Issue Labeler`, `Issue Translator` — need upstream
  bot secrets; fail on every issue event

Keep enabled: `fork-ci`, `fork-release`, and `upstream-sync-check` (appears after it exists on
the default branch). Disable inherited `rust-release*` workflows; the fork release workflow owns its matrix. The stale `.github/workflows/native-multi-account-live.yml`
entry is a deleted temporary workflow that can never run again; ignore it.

The `upstream-sync-check` workflow (weekly, metadata-only, ~1 minute) opens an
issue when a new stable tag exists, listing which contact-surface files changed
upstream. Scheduled workflows only run from the repository's **default
branch** — set the default branch to the integration branch (or copy the
workflow there) for the schedule to fire.

Sync steps (merge-based: the integration branch contains PR merge commits, so
rebasing would replay dozens of commits one by one and force-push the default
branch; a merge resolves conflicts once and keeps history append-only):

1. `git fetch upstream --tags`
2. `git checkout -b sync/rust-vX.Y.Z feature/native-multi-account`
3. `git merge rust-vX.Y.Z` — resolve conflicts once (usually only in
   `core/src/session/turn.rs`; the fork's insertions are marked by
   `execution_auth` / `failover` identifiers).
   Merge sync PRs with a merge commit, never squash. A squashed sync leaves no
   upstream ancestry, so the next merge reports hundreds of false conflicts. If
   that happened, take the tree from
   `git merge-tree --write-tree --merge-base=<previous tag> HEAD <new tag>` and
   record both parents.
4. Verify:
   - `cargo check -p codex-login -p codex-core -p codex-app-server-protocol -p codex-app-server -p codex-cli`
   - `just test -p codex-login && just test -p codex-config`
   - `just test -p codex-core -E 'test(failover) or test(account_transition) or test(preemptive)'`
   - `cargo clippy --tests -p codex-login -p codex-core -p codex-cli -- -D warnings`
   - Regenerate if protocol/config shapes moved: `just write-config-schema`,
     `python3 codex-rs/app-server-protocol/scripts/write_schema_fixtures.py` (plus `--experimental`)
5. **Auth-format check**: if upstream touched `codex-rs/login/`, confirm the
   per-profile credential homes (`CODEX_HOME/auth-profiles/<id>/auth.json`) still
   load. Upstream migrations only run against the root `CODEX_HOME`; a
   credential format change may need a fork-side migration for profile homes.
6. Update `.github/upstream-baseline.txt` to the new tag, push the sync
   branch, open a PR into `feature/native-multi-account`, merge once
   `fork-ci` is green, and close the sync issue.

### Scheduled Cursor agent (recommended)

Create a weekly scheduled cloud agent with a cheap/Auto model and this prompt:

> Check whether openai/codex has a stable release tag newer than
> `.github/upstream-baseline.txt` on this fork. If not, stop. If yes, create
> `sync/<tag>` from `feature/native-multi-account`, run `git merge <tag>`, and
> follow the verification commands from FORK_MAINTENANCE.md. If the merge is
> conflict-free and tests pass, update `.github/upstream-baseline.txt` to the
> new tag, push the branch, and open a PR titled "sync: <tag>". If there are
> merge conflicts in contact-surface files or test failures, do NOT guess:
> push whatever is safe, then summarize the conflicting hunks and failing
> tests in the PR/issue and explicitly state that a human or a stronger model
> must finish the adaptation.

This keeps the cheap agent on mechanical work and escalates judgment calls.

## Releases

Releases are built by the fork-owned `fork-release` workflow (free standard
runners: Apple Silicon macOS, x64/arm64 Linux, x64/arm64 Windows). The inherited
`rust-release*` workflows need Apple signing, R2 buckets, and self-hosted
runners — they will fail if they fire on a release tag; disable them in the
Actions UI when they first appear.

- **Tag format**: `rust-vX.Y.Z-ma.N` — upstream baseline plus a fork
  iteration. The binary is stamped `X.Y.Z+ma.N`, and the in-app update check
  compares both the upstream base and the numeric fork iteration, so users
  also get upgrade prompts for fixes on the same baseline.
- **Releasing**: run `gh workflow run fork-release.yml -R gps949/codex --ref feature/native-multi-account`
  after pushing the integration branch. Omit the tag to choose the next free fork iteration,
  or pass `-f tag=rust-vX.Y.Z-ma.N` for an explicit version. The workflow requires successful
  `fork-ci` for the exact source SHA before creating a tag, builds all five bundles, and
  publishes a GitHub release with the archives and `SHA256SUMS`. A direct fork-tag push is also supported.
  The installer verifies checksums when available and leaves the existing
  installation intact if verification fails.
- **Order of operations**: sync + verify first, tag only from a green
  integration branch. Never tag a release from an unsynced/untested state.
- **Install (users)**: download the asset for the platform, extract, put
  the complete package in one directory and add its `bin/` directory to PATH.
  Keep `codex-package.json`, `codex-resources/` and `codex-path/` beside `bin/`. No compilation needed. Linux builds link against system
  OpenSSL 3 (any 2022+ distro).

### Coexistence with the official binary (audited)

Verified safe by design — no user action needed:

| Surface                        | Why it is safe                                                                                                                                            |
| ------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `config.toml` `[account_pool]` | Official builds ignore unknown config sections (only `--strict-config` rejects them)                                                                      |
| Root `auth.json`               | The pool never rewrites it; per-profile credentials live under `auth-profiles/<id>/`                                                                      |
| OS keyring                     | Entries are keyed by each credential home's path, so profiles and the root login never collide                                                            |
| SQLite state DB                | Upstream explicitly tolerates databases migrated by a newer binary running in parallel                                                                    |
| Sessions/rollouts              | Official builds ignore the fork's provenance metadata; items they write are genuinely root-account items, so pool attribution stays correct               |
| Sibling helper binaries        | Each installation resolves helpers next to its own executable                                                                                             |
| Self-update                    | The fork checks its own releases; npm/brew updates of the official build never touch the fork's install dir                                               |
| Daemon socket                  | The fork checks both version and managed executable contents before reuse; unmanaged sockets require an explicit stop                                     |
| Remote control                 | Enrollment uses the selected primary-login AuthManager; pool rotation never re-pairs the remote identity; daemon spawns this CLI, not packages/standalone |

Remaining edge cases (documented, not auto-fixable):

- Running the **official** binary with `--strict-config` against a config that
  contains `[account_pool]` errors out; drop the flag or the section.
- An **old official client** (for example a tool-bundled build) may reuse a
  fork daemon it finds on the socket — protocol drift between distant upstream
  versions is upstream's own compatibility domain, not widened by the fork.
- Hook scripts written for older Codex versions may need updating to the
  current hook JSON format regardless of fork vs official.

- **After swapping binaries, restart the shared daemon**: the TUI reuses an
  already-running local app-server daemon socket when one exists. A daemon
  left behind by the official binary (or an older fork build) does not know
  the `accountPool/*` methods, so `/account` fails with "accountPool/read
  failed". Run `codex app-server daemon stop` (fork binary) and relaunch.
- **Remote-control / app-server daemon uses this CLI, not `packages/standalone`**:
  official Codex desktop / `chatgpt.com/codex/install.sh` keep a managed install
  under `~/.codex/packages/standalone/current`. This fork's
  `codex remote-control start` and `codex app-server daemon *` spawn
  **the invoking CLI binary** instead, refuse the official hourly updater, and
  replace a running daemon when its version does not match this CLI. Do not run
  official `app-server daemon bootstrap` beside the fork; it would fight for the
  same control socket.
- **Self-update is intentionally disabled** in this fork: `codex update` and
  the TUI upgrade prompt would otherwise reinstall the official binary over
  the fork. Update checks point at this fork's releases; `codex update` prints
  a pointer to the releases page instead of executing an installer.

## Lessons from the 0.159 sync

- **Application network permits.** Upstream revokes every outstanding
  network permit when the account owner changes, which fails in-flight config
  loads and quota reads. The pool rotates accounts on its own, so its
  `AccountPoolExternalAuth` declares `rotates_within_application_login()`;
  `AuthManager::set_cached_auth` then keeps outstanding permits for pool
  rotations while real logins, logouts and account changes still revoke them.
  `set_cached_auth` must never wait on the external-auth lock:
  `clear_external_auth` calls it while holding that lock for writing.
- **Remote control ownership.** Remote control follows the shared
  `AuthManager` (upstream behavior: logins and logouts retire the relay) unless
  `account-profiles.json` exists; with a pool it stays pinned to a separate
  primary-login manager so pool rotation never re-pairs it.
- **Workspace routing owner.** `AuthManager::workspace_routing` rejects a
  request captured for another account or seat before running discovery, even
  when discovery would report no route.
- **Upstream tests that do not apply to the fork.** `codex-cli` daemon
  packaging tests (`app_server_daemon`, `daemon_startup`, `worktree`), `update`
  and `queue` assume the official standalone install and updater; the fork
  binds the daemon to the invoking CLI and disables `codex update`. TUI and
  core snapshot tests that print the version fail on release-tag baselines,
  where `Cargo.toml` is stamped instead of `0.0.0`. Network-proxy and skills
  tests depend on the local network and on the user's own skills directory.
  None of these gate the release; `fork-ci` runs the account-focused subset.
- **Tooling pitfalls.** Two worktrees must not share a `CARGO_TARGET_DIR`:
  Cargo hashes workspace path dependencies relative to the workspace root, so
  they overwrite each other's artifacts. Never `git add -A` right after a test
  run; pending `*.snap.new` files are now ignored, but review snapshots with
  `cargo insta` and accept them deliberately.

## Reset-credit automation

Automatic redemption is **opt-in and rule-bound** because credits are a
limited resource and some users prefer waiting for a nearby natural reset or
saving credits for an account-wide reset event:

```toml
[account_pool]
auto_reset_credits = "when_pool_exhausted" # default: "never"
auto_reset_credit_min_wait_minutes = 60    # skip when the natural reset is closer than this
```

Rules: automation only triggers when **every** pool account is exhausted
(rotating to a free account always wins over spending a credit), and only when
the earliest natural reset is further away than the configured wait threshold.
One credit is redeemed for the account that just failed; the turn then
continues on that account. Failures fall back to the normal pool-exhausted
error. Manual redemption (TUI `/status`, app UI,
`account/rateLimitResetCredit/consume`) is unaffected.

The Cargo and Bazel lockfiles were verified during the 0.175.0 synchronization.
The fork release workflow now uses the pinned Bazel native Voice recipes; keep
both lockfiles current when dependency edges change.

## Fork feature roadmap

All originally planned items are implemented: the `/account` TUI picker,
`accountPool/read|use|updated` app-server APIs, preemptive switching, cooldown
fallback, keep-alive, per-profile re-login and enable/disable, remote-control
identity pinned to the selected primary login (pool rotation does not re-enroll), opt-in
reset-credit automation, paid overage credits fallback (`use_overage_credits`), and the failover integration test.

## 0.175.0 release compatibility

- The fork follows official `rust-v0.175.0` and its Rust 1.99.1 toolchain. Request-bound account identity, paid overage credits fallback, and portable compaction are retained through the upstream sampling and authentication refactors; stable account notifications include both the pool snapshot and the upstream routing-update reason.

- Voice requires the complete canonical package, including its same-commit helper and native runtime. The release gate moves the assembled package and verifies CLI/helper discovery, runtime initialization and clean shutdown without opening audio devices or calling the backend. Physical microphone/speaker and account entitlement remain runtime requirements.
- macOS packages use local ad-hoc signatures, not Apple notarization. The Voice runtime requires macOS 14 or newer. Linux packages target GNU libc and system OpenSSL 3.
- The installer requires Python 3.9 or newer to validate canonical archive metadata and resource hashes. It keeps the package intact and activates the CLI only after validation. Older flat releases remain supported.
- Native MAv2 now treats legacy numeric `fork_turns` values as full history. Use `none` for a fresh task and `all` for complete inheritance; a number no longer limits context to the last N turns.
- Default model roles use reviewed exact model IDs with validated catalog metadata. Description-only changes do not assign unknown models to a tier. Explicit per-model roles still take precedence.
- Routing observations retain the latest compatible record and a bounded local history of 64 decisions. They contain model/effort/source/scope/application/time/reason, not prompts or credentials; they are not measurements of subscription savings.

Canonical installer generations are kept under `CODEX_INSTALL_DIR/.codex-packages` so running processes and manual rollback retain their resources. By default `install.sh` retains the latest `CODEX_KEEP_GENERATIONS` (`2`) generations and prunes older inactive ones (`CODEX_KEEP_GENERATIONS=0` disables pruning).

## Fork CI & release performance architecture

- **`fork-ci` fast paths and caching**: pure documentation/spelling commits (`*.md`, `.codespell*`) run `codespell` + `Prettier` and finish green in ~25s so `wait-for-fork-ci.sh` remains satisfied on exact `HEAD` SHAs without rebuilding Rust. Full runs use 3-way parallel compilation with `clang` + `lld`, bounded 2-thread `nextest` execution for subprocess-heavy daemon tests, `Swatinem/rust-cache` with `cache-all-crates: "true"` (compact debug-stripped non-incremental `rlib`/`rmeta`), cached + SHA256-verified `rusty_v8` archives, and `kind(lib)` / `binary(=all)` `nextest` target pruning.
- **`fork-release` caching and two-stage ThinLTO safety**: `.github/actions/fork-voice` restores and saves both the Bazel repository cache and a dedicated Voice `--disk_cache` (shutting down the Bazel JVM afterward so ThinLTO reclaims ~2 GiB RAM), `.github/actions/setup-rusty-v8` caches prebuilt V8 archives while verifying trusted checksums every run, Linux builders keep `ubuntu-22.04` (`glibc 2.35` baseline) with `clang` + `lld`, and `Build codex` splits into a multi-core `release-libs` pass (`4` jobs on Linux/Windows, `3` on macOS) followed by a memory-bounded `release` ThinLTO binary link pass (`2` on Linux `lld`, `1` on macOS/Windows) over the exact same `-p` package set so shared features unify once without OOMing standard runners.
