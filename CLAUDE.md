# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Contributing (read before your first commit)

These rules bind every contributor, human or agent, and take precedence over any tool's
defaults, commit attribution lines included.

- The hooks are required (see Git Hooks); agent sessions install them on start. Never
  commit or push with `--no-verify`; if a hook trips on unrelated work in progress, stash
  it and let it run.
- Ask the maintainer first, and never bundle into a larger change: new `unsafe` or
  `#![feature]`; a new dependency, `[patch]` section or `vendor/` directory; wiping keys or
  buffers (`zeroize` was rejected, use a redacting `Debug`); any binary file (test inputs
  are generated in the test, or pinned by URL and checksum as in
  `microthumb/tests/raw_fixtures/`); renaming or rewording anything shipped (public items,
  FFI/JS exports, error messages, callback names and payloads). The diff policy (see Git
  Hooks) blocks, on commit and in CI, added or changed `unsafe`, `[patch]`, `[replace]` or
  `[source]` sections, `vendor/`, git dependencies not pinned to a full `rev` or not under
  the maintainer's GitHub accounts, `zeroize`, and binary files that no `README.md` or
  `generate.sh` in their directory names. A new crates.io dependency is only listed, as a
  new `Cargo.lock` package, and `#![feature]` and renamed or reworded shipped items are
  left to review.
  The workspace lints deny `unsafe_code`: each existing site sits under a commented
  `#[allow(unsafe_code)]`. They deny `clippy::cast_possible_truncation` with no exceptions:
  a cast that could truncate becomes `T::try_from`, or `num_traits::ToPrimitive` from a
  float, and the diff policy blocks an allow of it. Every crate inherits them with
  `[lints] workspace = true`, and the diff policy blocks a `Cargo.toml` with a `[package]`
  table but without it.
- Fixes to pre-existing code and behaviour changes to shipped features are standalone
  commits at the front of the branch. Refactors change no behaviour. One logical change
  per commit, and follow-up fixes are folded into the commit they correct.
- Messages describe the change as an engineer would: cite only hashes that exist, no audit
  or review framing, no claim of a check you did not run, and no attribution trailers,
  session links, agent names or finding IDs (in PRs, tags and branch names too). Never
  commit planning notes, reports or screenshots.
- Without a test account, run `cargo test --lib` and
  `cargo test -p filen-sdk-rs --lib -F cache`, and name the live suites you did not run
  (`[test]` in a commit message or PR title makes `test.yml` run them in CI).
- Run the `house-review` skill over the branch before asking for review.
- The detailed rules are skills in `.claude/skills/`: `clean-rust` and
  `clean-rust-filen-rs` for any Rust, `types-serde-conventions` for API and binding types,
  `commit-work` and `fold-fixups` for history. Agents that do not load skills: `AGENTS.md`.

## Agent sessions and workflows

- Keep work queued, above all before nights and weekends. When the user has already named
  the next stage, or your report recommends a follow-up that needs no decision, launch it
  in the same turn. Launch the decision-independent part of a plan before asking anything,
  and put every open question into one AskUserQuestion call instead of asking them one at a
  time; a pending question must not hold back work that could run. Stop for the user only
  for the maintainer-approval list under Contributing, a change to shipped behaviour, or a
  design fork with no recommended default. A change too large for one agent is split (the
  seam first, then one agent per call site or file, then an integrator), not declined;
  escalate only if the split also fails.
- Shape a multi-commit workflow as a pipeline: review increment N while N+1 is being
  implemented. Fixers write `fixup!`/`amend!` commits against N instead of amending HEAD,
  and the lane ends with one `fold-fixups` pass. One validator per lane runs the full live
  suite (see Test notes). Set `model` explicitly on every agent (an unset one inherits the
  main session's model) and give each a stable `label` such as `impl:<increment>` or
  `fix:<increment>:<n>`.
- Waiting on a long run: a workflow agent's prompt cache expires after about 5 minutes, so
  a blocking wait longer than that makes the next turn re-write its whole context. In a
  workflow agent keep each blocking wait (`sleep`, `until` loop, `timeout`) under about
  270 s and re-issue it until the run finishes. In the main session, launch the run with
  `run_in_background` and end the turn; its completion notification resumes you. Start a
  fresh agent per increment with a short handoff note instead of carrying one agent past
  about 200k tokens of context.

## Build & Test Commands

```bash
# Build entire workspace
cargo build

# Run all tests (requires env vars for integration tests)
cargo test

# Run tests for a specific crate
cargo test -p filen-sdk-rs
cargo test -p filen-mobile-native-cache

# Run a specific test
cargo test -p filen-sdk-rs --test file_tests test_name

# Unit tests only (no network, no test account needed)
cargo test --lib

# Cache engine: unit tests / live integration tests
cargo test -p filen-sdk-rs --lib -F cache
cargo test -p filen-sdk-rs --test cache_tests -F cache

# The web clock's tests (src/clock/wasm.rs) and the network state's (src/network/wasm_tests.rs)
# on wasm32 under node, from filen-sdk-rs/ (the
# crate's other unit tests do not build for wasm32); the runner is wasm-bindgen-cli's, at the
# Cargo.lock version of wasm-bindgen. ci-wasm runs them
CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER=wasm-bindgen-test-runner \
  cargo test --target wasm32-unknown-unknown -F wasm-full --test web_clock_tests --test web_network_tests -Z build-std=panic_abort,std

# Lint
cargo clippy

# Build with HEIF decoder support (needs meson + ninja, and nasm on x86 —
# see Toolchain > Native build prerequisites)
cargo build --features heif-decoder

# Desktop Node-API addon (`napi` feature, package-scoped): build it into
# filen-sdk-rs/web/node/ (build:napi:release for an optimized one), then smoke-test it
# offline under node; check:napi-parity compares its typings with what ubrn generates
# from this tree (it builds the uniffi cdylib and the ubrn CLI first; --reference <dir>
# takes generated ubrn TS instead) and fails on a difference not in
# napi/parity-allowlist.json, or on an allowlist entry that no longer fails. The smoke test
# also runs a real rclone daemon when FILEN_TEST_RCLONE names an rclone binary
# (scripts/fetch-rclone.sh <dir> downloads the managed release and prints its path)
npm --prefix filen-sdk-rs/web run build:napi
npm --prefix filen-sdk-rs/web run test:napi
npm --prefix filen-sdk-rs/web run check:napi-parity
# Live: the addon drives a real sync on a fresh remote directory, which test-utils'
# remote-test-dir lends it (cargo run, package-scoped), and with FILEN_TEST_RCLONE serves the
# account over webdav. TEST_EMAIL / TEST_PASSWORD from the environment or the nearest .env up
# from the package; skipped without them
npm --prefix filen-sdk-rs/web run test:napi:live
# The rclone daemon against a real rclone whose remotes alias a local directory (no account):
# FILEN_TEST_RCLONE, or -F rclone-managed,test-seams for the managed download
FILEN_TEST_RCLONE=/path/to/rclone cargo test -p filen-sdk-rs -F rclone,test-seams --test rclone_daemon_tests
# The CLI's tests: the targets that log into the test account are gated on `cli-live-tests`
# (filen-cli/Cargo.toml lists them); without it only the offline ones build
cargo test -p filen-cli -F cli-live-tests
# Cloud Files: the core's unit tests run on fakes on every host; the Windows layer's need Windows.
# helper_spawn spawns the helper binary and helper_secrets checks its lines and logs for a
# session's secrets, both offline; cloud_files_live logs into the test account and takes its
# drive-write lock (test.yml runs it nightly in test-sync-engine, single-threaded)
cargo test -p filen-cloud-files --lib
cargo test -p filen-cloud-files -F test-seams --test helper_secrets --test helper_spawn
cargo test -p filen-cloud-files -F test-seams --test cloud_files_live -- --test-threads=1
# Its test-seams targets (the live suite, helper_secrets, the VM harness examples), as the hooks
# and CI lint them; add --target x86_64-pc-windows-gnu off Windows for its Windows layer
cargo clippy -p filen-cloud-files -F test-seams --all-targets
```

Integration tests require environment variables (can be in `.env`):
```bash
TEST_EMAIL="test@example.com"
TEST_PASSWORD="password"
TEST_SHARE_EMAIL="share@example.com"  # for sharing tests
TEST_SHARE_PASSWORD="password"
```

Test notes:

- Every test in a run shares the single account from your `.env`, and the server grants the
  named `drive-write` resource lock (`Client::lock_drive`) to one holder at a time, so
  drive-mutating tests (notably `cache_tests`) serialize on it. Expect long wall-clock times
  and avoid running several test binaries in one parallel pool — contention starves the
  convergence polls and tests start failing.
- Run live tests in tiers. While iterating on an increment, run the unit tests plus only the
  live tests for what you touched (`--test <target> -- <module or test filter>`). Run a full
  live target once per finished stage or branch tip, and before handing the branch over,
  not after every commit: each full drive-mutating suite takes tens of minutes and holds
  the lock for all of it. After a failure, rerun the failing test alone
  (`-- --exact <path::name>`) before rerunning the suite.
- Every `test.yml` run takes the same `drive-write` lock: the scheduled one (cron 00:00 UTC,
  often starting late, about 4 h, sometimes ending after 06:00) and any dispatched or `[test]`
  run, which can start at any hour. Its `test-sync-engine` job holds the lock for most of its
  two hours, and while it runs CLI commands wait minutes for the lock. If your test account
  is the one CI uses, do not start a full live run while one is in progress: check
  `gh run list -R FilenCloudDienste/filen-rs --workflow test.yml --status in_progress` first,
  whatever the time. An overlapping run gets about 2x slower and fails tests that pass alone,
  above all those that wait on the cache with a budget of their own.
- `dir_tests::size` sleeps ~80 minutes waiting out the backend's throttled size
  recomputation, so it is `#[ignore]`d. Run it explicitly with
  `cargo test -p filen-sdk-rs --test dir_tests size -- --ignored` when you mean to exercise
  the size endpoint.
- `filen-mobile-native-cache` is a UniFFI crate; build/test it with
  `cargo build -p filen-mobile-native-cache`.

## Feature Flags

`filen-sdk-rs` (most flags are additive and off by default; `default = ["multi-threaded-crypto", "archive"]`):

| Feature | What it enables |
|---------|-----------------|
| `cache` | SQLite metadata cache (`src/cache/`, `rusqlite`); gates the `cache_tests` / `cache_search_tests` test targets |
| `uniffi` | UniFFI scaffolding for the mobile bindings |
| `napi` | Node-API addon (napi-rs) for the desktop app, its TypeScript matching what ubrn generates for the same items (`src/js/napi/`; items opt in with `#[js_type(.., napi)]` / `#[napi_export]`). Adds the crate's `build.rs` (`napi_build::setup()`'s link args). Scope: `init`, `setLogLevel` and `setNetworkOnline` (`js/napi/mod.rs`), `FilenSdkError` (`js/napi/error.rs`), the managed futures (`PauseSignal`, `ManagedAbortController`, `ManagedAbortSignal`, `js/napi/managed.rs`), login (`UnauthJsClient.fromConfig`, `fromStringified`, `health` and `login`), the client's own calls (`toStringified`, `health`, `reconnectSocket`, `setRequestRateLimit`, `setConcurrency`, `setFileIoMemoryBudget`, `setMaxConcurrentFiles` and `setBandwidthLimits`; all in `auth/js_impls.rs`), cache configuration (`configureCache`, `cache/js_impl.rs`), files and directories (`root`, `getDir`, `getDirOptional`, `createDir`, `listDir` and `listDirRecursiveWithPaths`, `fs/dir/js_impl.rs`; `getFileOptional` and `getFileByStableUuidOptional`, `fs/file/js_lookup.rs`), the shared-with-me listings (`listInSharedRoot`, which wasm names `listInShared`, and `listSharedDir`, `connect/js_impls.rs`), contacts and chats (`getContacts`, `getBlockedContacts`, `connect/js_impls.rs`; `listChats`, `chats.rs`), the socket (`addEventListener`, which returns a `ListenerHandle`, and `isSocketConnected`, `socket/js/napi_impl.rs`; `getLastEventIds`, `socket/js/mod.rs`), `downloadFileToPath`, `uploadFile`, `downloadDirRecursively` and `uploadDirRecursively` (`io/js_impl/napi_impl.rs`; a call's callback object is one weak threadsafe function called NonBlocking on an unbounded queue, `js/napi/listener.rs`, and the call settles only once the JS thread has made every callback call queued before, unless it was aborted), `uploadFileFromBytes` (a file from memory, its bytes copied once) and `uploadFileFromReader` (one from a Web `ReadableStream` as on wasm, pulled a read at a time through a weak threadsafe function, `js/napi/stream.rs`, and cancelled on an abort or a failure), neither of which takes a callback object, `takeFileTurn` (napi only: a turn among the client's files-at-once slots for a file another client moves, in line with its own transfers, held by the `FileTurn` it resolves with until `release`, an abort of its managed future or garbage collection, its pause freeing the slot as a transfer's does, `js/napi/turn.rs`), and, with `sync-engine`, the sync engine (`sync_engine/js_impl/napi_impl.rs`; its listener is one weak threadsafe function the delivery thread calls in Blocking mode, and an engine belongs to the Node environment that opened it, whose cleanup hook closes it; its `preparePair` takes a callback object, `onProgress`, one weak threadsafe function called NonBlocking on an unbounded queue as for the transfers, and settles only once the JS thread has made every call queued before, unless it was aborted) and, with `rclone`, the rclone daemon (`rclone/js_impl/napi_impl.rs`; a daemon belongs to the Node environment that started it, whose cleanup hook stops it). One Node environment per process, the Electron main process (or a `utilityProcess`); the commander runtime serves it as it serves uniffi. Desktop targets with Windows on msvc only (napi-build panics on windows-gnu). Native only, and never with `uniffi`: both combinations are a `compile_error!` in `lib.rs` |
| `http-provider` | Local `axum` server handing out `http://127.0.0.1` URLs for remote files (range requests), so platform media players can stream them |
| `wasm-full` | Browser WASM build (with threads) |
| `service-worker` | WASM service-worker build |
| `multi-threaded-crypto` | `rayon` / `wasm-bindgen-rayon` parallel crypto |
| `oslog` | The os_log sink (`tracing-oslog`) on every Apple target; iOS has it regardless. Off, macOS logs `fmt` to stdout, which the desktop app captures. `filen-mobile-native-cache` turns it on |
| `archive` | Compress / extract (`fs::archive`) and its codec crates; `wasm-full` turns it on, and on wasm it refuses to build without `wasm-full` |
| `malformed` | Test-only seams that put malformed state on the server on purpose (`create_malformed_dir` / `create_malformed_file` write arbitrary metadata, `create_dir_with_name_hash` bypasses the case-insensitive name dedup) — never enable in production |
| `sync-engine` | Local folder <-> remote folder sync engine (`src/sync_engine/`); implies `cache`, adds the `notify` watcher; native only. Gates, with `uniffi`, the binding's `sync_engine_js_tests` |
| `rclone` | rclone as a child process (`src/rclone/`) from a binary the app ships (`RcloneBinary::Bundled`, checked against an optional SHA-256): `RcloneDaemon` runs one `rclone rcd` and drives it over its rc API, with no secret in its argv, environment or files; native only. With `napi` or `uniffi`, its binding (`JsClient.startRcloneDaemon`, `JsRcloneDaemon`, the `rclone*` functions, `FilenSdkError.rcloneRefusal`). With `test-seams`, gates `rclone_daemon_tests`, which run a real rclone (`FILEN_TEST_RCLONE`, or the managed download with `rclone-managed`) against a local directory, no account needed |
| `rclone-managed` | `rclone` plus what filen-cli uses besides the daemon: the managed installation, a pinned rclone release downloaded into a directory (`RcloneBinary::Managed`), and `run_rclone`, which runs any rclone command in the foreground with the account as its `filen` remote (from the environment, nothing on disk) and returns a handle (`RunningRclone`) that stops it with SIGTERM, unless the terminal's Ctrl-C reached it already, and kills it after a grace period. filen-cli turns it on. Gates the live `network_drive_tests`, which mount through the daemon |
| `os-network` | `network::watch_os_network`: the OS tells the SDK whether the device has a network (`set_network_online`), for a host with no word of its own (filen-cli turns it on): the dynamic store's global IPv4/IPv6 keys on macOS (`system-configuration`), the connectivity hints on Windows 10 2004+ (resolved at run time; none before), on Linux the kernel's route to a public IPv4/IPv6 address over netlink, as `ip route get` (`nix`'s `socket`). Never started when a proxy carries the requests. For executables only (nothing it starts is stopped). Native only; nothing elsewhere |
| `heif-decoder` | Thumbnail decoding for HEIF/HEIC — and AVIF, which the vendored libheif decodes through the same container path on its dav1d backend |
| `bench-internals` | Exposes `cache::bench_support` for the insertion benchmark, and `sync_engine::probe` for the `sync_engine_probe` per-phase probe |
| `test-seams` | Test-only: exposes the bulk operations, a generic bulk post and the item builders (`*_for_test`) the live `bulk_tests` drive every `bulk/*` endpoint with — never enable in production |
| `sync-engine-live-tests` | Test-only: implies `sync-engine` and gates the live `sync_engine_blackbox_tests` / `sync_engine_stress_tests` / `sync_suite` targets, so the test matrix's workspace-root `cargo test` (where filen-cli turns `sync-engine` on) does not build them; only `test.yml`'s sync engine jobs and the sync engine clippy pass enable it — never enable in production |

The mobile bindings build is `-F uniffi,heif-decoder,http-provider,cache,sync-engine` (see
`filen-sdk-rs/web/ubrn.config.yaml`); `uniffi` together with `sync-engine` compiles the sync
engine's binding (`sync_engine::js_impl`); so does `napi` together with `sync-engine`, for the
desktop addon (`build:napi` enables both). Likewise `rclone` with either binding compiles the
rclone daemon's (`rclone::js_impl`): `build:napi` enables it, and so does the parity check's
uniffi reference, which the mobile build leaves out.

`filen-cloud-files` (no default features):

| Feature | What it enables |
|---------|-----------------|
| `test-seams` | Test-only: exposes the fake drive, the fake OS and platform and the in-memory key store (`test_support`), and gates the live `cloud_files_live` suite, the offline `helper_secrets` check and the Windows VM harness examples — never in a shipping build |
| `heif-decoder` | HEIC, HEIF and AVIF thumbnails for File Explorer, through `filen-mobile-native-cache/heif-decoder` (the vendored libheif, libde265 and dav1d, so the native build prerequisites below). Off by default, so package-scoped builds and the hooks need no C++ toolchain; the desktop app's helper build turns it on |

## Git Hooks

Hooks live in `scripts/git-hooks/` and are required. Claude Code sessions install them
automatically (`.claude/hooks/SessionStart.sh`, which also lists any tools the hooks need that
are missing); otherwise run `./scripts/git-hooks/install.sh` once per clone or worktree (it
sets `core.hooksPath`).

The split between them is `heif-decoder`: **nothing pre-commit runs enables it**, so
committing never triggers a vendored C++ build and needs no `meson` / `ninja` / `nasm` /
wasi-sdk. Every `heif-decoder` pass lives in pre-push.

- **pre-commit** — `cargo fmt --all --check`, `cargo fmt` inside `filen-sdk-rs`, `taplo
  lint`/`fmt --check`, `sqlfluff` on staged `.sql`, then seven clippy passes: workspace
  (`--exclude heif-decoder --all-targets -F filen-cli/cli-live-tests`), `-p filen-sdk-rs -F uniffi,http-provider`,
  `-p filen-sdk-rs -F sync-engine-live-tests,malformed --all-targets`,
  `-p filen-cloud-files -F test-seams --all-targets` and
  `-p filen-sdk-rs -F napi,cache,sync-engine,rclone --all-targets` (the same commands as ci-linux), and
  wasm32 `-F wasm-full,cache` + `--no-default-features -F service-worker` (both run from the
  `filen-sdk-rs` directory). **On a cold cargo cache this takes several minutes** — warm the
  cache by running those clippy invocations first, or the commit may be killed by a tool/CI
  timeout mid-hook. A missing tool stops the commit with an install message instead of
  skipping its check: `taplo`, the wasm32 target, brew LLVM on macOS (the `cache` wasm pass
  cannot run without it, and dropping the feature would report ok on a configuration nobody
  ships), and `sqlfluff` when `.sql` files are staged. It also runs
  `scripts/check-diff-policy.sh` on the staged changes, which blocks what needs the
  maintainer's approval (see Contributing): `[patch]`/`[replace]`/`[source]` sections,
  `vendor/`, git dependencies not pinned to a full `rev` or not in a repository under
  `github.com/Enduriel` or `github.com/FilenCloudDienste`, `zeroize`, added or changed
  `unsafe` code, an allow of `clippy::cast_possible_truncation` (it has no exceptions) or of
  `clippy::pedantic` (which would switch it off), and binary files, added or changed, whose
  name no `generate.sh` or `README.md` in the same directory mentions. It also lists, without
  blocking, new `Cargo.lock` packages and new majors of existing ones (`sha2 0.11`), each to
  be justified in the PR, and every added `#[allow]`/`#[expect]` line, each of which needs a
  comment naming its tradeoff. Commit an approved change with `SKIP_DIFF_POLICY=1`;
  nothing else is a reason to set it. Branch Lint still reports it, in its last step, so the
  PR shows what was approved.
- **commit-msg** — rejects `Co-Authored-By` trailers (in any case, indented or spaced),
  generated-by lines and the robot emoji, session links, review finding IDs (`F042`), audit
  or review framing (`auditor`, `audit finding`, `audit follow-up`, `per the audit`,
  `review finding`, `review found`), and cited commit hashes that do not exist in this
  repository; cite another repository's commit as `<repo>@<sha>`.
  `fixup!`/`squash!`/`amend!` subjects pass, so the `fold-fixups` flow works.
- **pre-push** — first refuses to push unfolded `fixup!`/`squash!`/`amend!` commits. Then
  the heavier checks: the `heif-decoder` feature-combination clippy, `clippy --tests` (with
  `-F filen-cli/cli-live-tests`, as the workspace pass in pre-commit), the
  `-p filen-sdk-rs -F uniffi,http-provider,cache,sync-engine,rclone,test-seams --all-targets`
  clippy pass (rclone's uniffi exports and `rclone_daemon_tests`, as ci-linux runs it), both wasm32 passes on the feature sets `ci-wasm` uses (`-F wasm-full,cache,heif-decoder`
  and `--no-default-features -F service-worker,heif-decoder`, i.e. what `wasm-pack.sh`
  ships), full `sqlfluff lint .`, `cargo test --lib --no-fail-fast`, and a package-scoped
  `cargo test -p filen-sdk-rs --lib -F uniffi,http-provider,cache,sync-engine` for the binding
  layers' tests (`fs/*/js_impl*`, `js/uniffi.rs`, `sync_engine/js_impl`), which are gated on
  `uniffi` and so never built by the workspace run, since no workspace member turns it on, and
  likewise `cargo test -p filen-sdk-rs --lib -F napi,cache,sync-engine,rclone` for `js/napi`'s (the test
  binary links without Node: napi's `dyn-symbols` resolves N-API only when Node loads the addon,
  and the tests touch none). This is the hook that needs `meson` / `ninja` (/ `nasm` on x86) and
  `WASI_SDK_PATH`; it stops with an
  install message rather than degrading the feature set. `SKIP_HEAVY_CLIPPY=1` builds no
  vendored C++ at all — it skips the `heif-decoder` passes, native and wasm, *and* adds
  `--workspace --exclude heif-decoder` to the remaining passes, which would otherwise build
  the crate anyway (see below); it is the escape hatch if you have no wasi-sdk; `SKIP_TESTS=1` and `SKIP_SQLFLUFF=1` skip theirs.

Neither hook is CI parity, by design: both run a subset. `ci.yml` additionally lints with
`filen-sdk-rs/cache` in the all-features pass, runs `clippy --tests -F cache` and a
package-scoped `clippy -p filen-sdk-rs --no-default-features -F uniffi,http-provider,cache,sync-engine --lib`
that builds the SDK without `archive`, cross-compiles for Android, iOS and Windows, and
builds and smoke-tests the napi addon on Linux, macOS and Windows and checks its typings
against ubrn's on Linux (`ci-napi`), and runs `rclone_daemon_tests` against the managed rclone
with FUSE 3 on Linux and WinFsp on Windows (`ci-rclone`), and on Windows lints
`filen-cloud-files -F test-seams --all-targets` and runs its offline `helper_secrets` and
`helper_spawn` — none of which the hooks attempt. `ci.yml`
runs only on `main`, `dev` and pull requests into them. Every other branch push, and every
pull request into `main` or `dev` (from a fork too), runs `branch-lint.yml`, the fast checks
a branch that skipped the hooks would miss: the diff policy and commit-message checks
against the pull request's target branch (`origin/main` for a push), unfolded fix-ups,
`cargo fmt`, `taplo`, and the `-p filen-sdk-rs -F uniffi,http-provider` clippy pass.

The sync engine's live tests run only nightly (or on a `[test]` commit/PR), in `test.yml`'s
`test-sync-engine` job: after the matrix and 2FA legs, Linux, V2 account, one
`!cancelled()` step per binary — `cache_tests`, `cache_search_tests`,
`sync_engine_blackbox_tests` and `sync_suite`, all `-p filen-sdk-rs -F sync-engine-live-tests,malformed`,
then the mobile binding's `sync_engine_js_tests` with `-F uniffi,sync-engine` and Cloud Files'
`cloud_files_live` with `-p filen-cloud-files -F test-seams` (its core on the fake OS, so
Linux serves), the engine and Cloud Files binaries with `--test-threads=1`, and last the
desktop addon's `test:napi:live` after a `build:napi`. The CLI's live targets (`-p filen-cli -F cli-live-tests`) run after that, in
`test-cli`, on the V2 and the V1 account and on Linux, macOS and Windows, all six legs one
after the other (`max-parallel: 1`) once test-wasm has finished too, so none of them overlaps
another, the sync engine's job or the wasm tests; the matrix legs, which share an account
three at a time, build only the CLI's offline targets.

The auto-formatter some editors/agents run on save does **not** match this repo's nightly
`cargo fmt` output and will fail the pre-commit gate. Run `cargo fmt -p <crate>` before
staging.

## Toolchain

Uses **nightly** Rust (`nightly-2026-02-20`) via `rust-toolchain.toml`. The nightly channel is required for the `higher-ranked-assumptions` feature. The `rust-src` component is required.

### Native build prerequisites

Everything below exists because `heif-decoder` compiles vendored C++ (libheif, libde265) and
vendored dav1d from source on *every* target. **You need the first four rows even if you never
touch thumbnails**: `heif-decoder` is a workspace member and the workspace declares no
`default-members`, so *any* cargo command run at the repo root builds it, whatever features
you asked for (`cargo build --unit-graph` at the root plans its `run-custom-build`). Leaving
the feature off does not help; `--workspace --exclude heif-decoder`, or a package-scoped
`-p <crate>` command, is the only way to skip them. Build scripts also run under
`cargo clippy`, not just `cargo build`.

| Tool | Needed for | Install |
|------|-----------|---------|
| submodules | any workspace-root cargo command — `heif-decoder/deps/` are git submodules | `git submodule update --init --recursive` |
| `cmake`, C++ toolchain | any workspace-root cargo command (libheif/libde265) | macOS: Xcode CLT · Ubuntu: `apt install cmake clang libc++-dev libc++abi-dev` |
| `meson`, `ninja` | any workspace-root cargo command — vendored dav1d, all targets | `brew install meson ninja` · `apt install meson ninja-build` · `choco install meson ninja` |
| `nasm` | any workspace-root cargo command on **x86/x86_64 only** (dav1d's SIMD); not used on arm64 or wasm | `brew install nasm` · `apt install nasm` · `choco install nasm` (add `C:\Program Files\NASM` to PATH) |
| brew LLVM | **macOS + wasm32 with `cache`** — Apple clang cannot target wasm32 for the bundled SQLite | `brew install llvm`; `wasm-pack.sh` and the hooks point `CC_wasm32_unknown_unknown` / `AR_wasm32_unknown_unknown` at it |
| `WASI_SDK_PATH` | **wasm32 with `heif-decoder` only** — there is no host C++ runtime for `wasm32-unknown-unknown` | see below |
| wasm32 target | any wasm build | `rustup target add wasm32-unknown-unknown` |

wasi-sdk, as `.github/workflows/ci.yml`'s `ci-wasm` job installs it (release **33**; >= 25 is
the floor, it must carry the `wasm32-wasi-threads` sysroot). Swap the asset for your host:

```bash
curl -sSfL -o /tmp/wasi-sdk.tar.gz \
  https://github.com/WebAssembly/wasi-sdk/releases/download/wasi-sdk-33/wasi-sdk-33.0-arm64-macos.tar.gz
mkdir -p ~/wasi-sdk && tar -xzf /tmp/wasi-sdk.tar.gz -C ~/wasi-sdk --strip-components=1
export WASI_SDK_PATH=~/wasi-sdk   # must contain share/wasi-sysroot
```

`filen-sdk-rs/wasm-pack.sh` and the pre-push hook both refuse to run without it, rather than
building a configuration that never ships.

The Windows MSVC targets build `heif-decoder` natively on Windows only. `aarch64-pc-windows-msvc`
builds it only on an arm64 Windows machine with an aarch64 Rust toolchain (the build script stops
otherwise; cross-building it from x64 Windows is not supported), and builds dav1d with clang-cl:
the full LLVM (clang-cl and lld-link) must be installed with its bin directory on PATH, and meson
must be >= 0.58; it needs no nasm and no `gas-preprocessor.pl`. The Windows gnu targets
cross-build it from macOS or Linux with the same rows above plus the target's mingw toolchain on
PATH; no other Windows architecture is supported. `x86_64-pc-windows-gnu` takes mingw-w64 (gcc,
libstdc++) with the posix thread model, which libheif's `std::thread`/`std::mutex` need and the
build script checks: `brew install mingw-w64` is posix; on Debian/Ubuntu install
`g++-mingw-w64-x86-64-posix`, and if the `-win32` variant is installed too, point
`update-alternatives --set` for `x86_64-w64-mingw32-gcc` and `x86_64-w64-mingw32-g++` at the
`-posix` binaries, since the final link runs the unsuffixed driver. `aarch64-pc-windows-gnullvm`
takes llvm-mingw (clang, libc++) with `CC_aarch64_pc_windows_gnullvm=aarch64-w64-mingw32-clang`,
`AR_..=llvm-ar` and the cargo linker set to the same clang. `CC_<target>`/`CXX_<target>` (or
`TARGET_CC`/`TARGET_CXX`, not a bare `CC`) override the compilers, a cache wrapper and arguments
included. Keep llvm-mingw off PATH for the x86_64 build. The C++ runtime links statically; a
gnullvm exe still needs llvm-mingw's `libunwind.dll` beside it, as without the feature.

## Workspace Structure

| Crate | Purpose |
|-------|---------|
| `filen-sdk-rs` | Core SDK — auth, file ops, crypto, FS abstraction, WebSocket |
| `filen-types` | Shared type definitions and serde utilities for all API types |
| `filen-macros` | Proc-macros: `#[shared_test_runtime]`, `#[js_type]`, derive macros (`HasUUID`, `HasName`, `HasParent`, etc.) |
| `filen-mobile-native-cache` | UniFFI bindings for iOS/Android; SQLite cache; sync between local and remote |
| `heif-decoder` | HEIF/HEIC decoder built from `libheif`/`libde265` C++ sources (git submodules in `deps/`) |
| `test-utils` | Shared integration test infrastructure (accounts, cleanup, async runtime) |
| `uniffi-bindgen` / `uniffi-bindgen-swift` | Thin wrappers to drive UniFFI codegen for Kotlin and Swift |
| `filen-cli` | CLI tool for interacting with Filen drive |
| `filen-cloud-files` | Windows files-on-demand provider on the Cloud Files API (cfapi): the platform-independent core (placeholders, hydration, local and remote changes) on the cache crate, the Windows layer (`src/os/win/`) and the `filen-cloud-files` helper binary the desktop app spawns; the core's tests run on fakes on every host |

`ruzstd` is pinned by rev to upstream main (`filen-sdk-rs/Cargo.toml`, 91a3a6eb4), not a crates.io
release: upstream's fix for bounding each block's decoded size, including a block's literals with
no sequences (#128), has not shipped yet. ruzstd 0.9.1 on crates.io lacks the literals part.
`fs/archive/decode/zstd.rs` fails the build against a ruzstd without the check. Its `unsafe` (in
the ring and decode buffers) is upstream's. Once a release carries the bound, switch to it with
the version requirement and drop the rev pin.

## Architecture

### Data Flow
```
Mobile Apps (iOS/Android)
    ↕ UniFFI (Kotlin/Swift)
filen-mobile-native-cache   ← SQLite metadata cache, sync logic
    ↕
filen-sdk-rs                ← core SDK: auth, FS ops, crypto, HTTP, sockets
    ↕
filen-types                 ← API request/response types, crypto primitives
    ↕
Filen Backend (HTTPS/JSON)
```

### `filen-sdk-rs` Internal Structure

- **`auth/`** — `Client` struct (the main entry point), HTTP client stack (Tower middleware: rate limiting, retry, bandwidth limits, auth injection), auth versions V1/V2/V3
- **`fs/`** — File system abstraction using a `Category` trait system with three implementations:
  - `Normal` — standard user drive
  - `Shared` — shared-with-me items
  - `Linked` — public link items
  - Generic enums (`DirType`, `NonRootItemType`, `RootItemType`) parameterized over `Category`
- **`api/v3/`** — thin wrappers around each Filen API endpoint (mirrors `filen-types/src/api/v3/`)
- **`crypto/`** — AES-GCM file encryption (v1/v2/v3), RSA, PBKDF2/Argon2 key derivation
- **`socket/`** — WebSocket event listener (native via `tokio-tungstenite`, WASM via `web-sys`)
- **`io/`** — local filesystem tree operations for sync
- **`sync/`** — drive locking (`ResourceLock`) and sync state
- **`sync_engine/`** (`sync-engine`, native only) — keeps a local folder in sync with a remote folder: cache snapshot + local `scan` + persisted SQLite `baseline` → `plan` → `guard` (mass-delete screen) → `apply`, plus `watch` (the continuous `notify` loop), `pause`, the `outcome`/`events` reporting types and `problem` (what is wrong with a pair, with its cause)
- **`rclone/`** (`rclone`, native only) — rclone as a child process: `binary` (which binary runs, bundled or managed), `daemon` (one `rclone rcd`, configured over rc), `rc` (its rc client), `watchdog` (stops rclone and its mounts when the host dies), `recovery` (the pidfile, stale daemons, the old client's rclone), `fuse` (the mount backend: macFUSE or rclone's `nfsmount` on macOS, WinFsp, FUSE 3), `mount` (mounts over rc), `serve` (serves over rc, every protocol authenticated but nfs, which is loopback-only, and checked to refuse an unauthenticated request) and `vfs` (the VFS options every role shares); with `rclone-managed`, `binary::managed` (the pinned download) and `passthrough` (`run_rclone`)

### `filen-types` Internal Structure

Types mirror the API surface: `src/api/v3/{dir,file,user,auth,...}/`. Custom serde in `src/serde/` handles API-specific formats (hex, timestamps, RSA keys, parent UUIDs).

### Encryption Versions

- **V1**: Legacy (MD5/SHA1-based)
- **V2**: PBKDF2 + AES-GCM, master keys
- **V3**: Argon2 + AES-GCM, DEK (Data Encryption Key) model

The `Client` dispatches to the correct version at runtime via `AuthInfo` enum.

### `filen-macros` Key Macros

- `#[js_type(import, export, wasm_all)]` — generates WASM/UniFFI bindings for types
- `#[shared_test_runtime]` — wraps async test functions with a shared Tokio runtime
- `#[derive(HasUUID, HasName, HasParent, HasRemoteInfo, HasMeta, CowHelpers)]` — derive traits used throughout `fs/`

### WASM / Platform Targets

`filen-sdk-rs` compiles to three targets:
- **Native** (default) — uses Tokio multi-threaded runtime, `tokio-tungstenite`, file system access
- **WASM** (`target_family = "wasm"`) — uses `wasm-bindgen`, `web-sys` WebSocket, `wasm-bindgen-rayon`
- **UniFFI** (`feature = "uniffi"`) — generates FFI scaffolding for mobile; used by `filen-mobile-native-cache`
- **napi** (`feature = "napi"`) — a Node-API addon for the desktop app (Electron main process),
  typed like the ubrn bindings: login and the client's settings, cache configuration, files
  and directories, transfers, the shared-with-me listings, contacts and chats, the socket's
  events and last event ids, the sync engine and the rclone daemon (the `napi` row of Feature
  Flags names each export, or for the sync engine and the rclone daemon the module holding them)

The `filen-sdk-rs/web/` directory contains the npm project for the browser WASM tests
(`web/main.test.ts`). Build the bindings with `bash wasm-pack.sh` run from `filen-sdk-rs/`
(the script uses relative paths and needs `WASI_SDK_PATH`), then run
`npm --prefix filen-sdk-rs/web test`.

The napi addon ships in the same `@filen/sdk-rs` package behind a custom export condition,
`filen-desktop` (`./node/index.js` and its `index.d.ts`), listed first in `exports["."]`. Nothing
sets it by default, so Node, Vitest, Vite SSR, jest, React Native and browser bundles resolve
exactly as before; the desktop app keeps `import ... from "@filen/sdk-rs"` and opts in by
configuration: `node --conditions=filen-desktop` (or in `NODE_OPTIONS`), the bundler's conditions
(`resolve.conditions` in Vite, `conditionNames` in webpack, `conditions` in esbuild), and TS
`customConditions: ["filen-desktop"]` with `moduleResolution` `bundler`, `node16` or `nodenext`.
`build:napi` writes the loader, the typings (prefixed with `napi/compat.d.ts`, what napi
cannot generate) and the host's `sdk-rs.<platform>.node` to `node/`, which is local build
output (git-ignored). `files` takes only the loader and the typings from it: the binaries ship as
napi's per-platform packages (`@filen/sdk-rs-<platform>`), which the loader falls back to when
`node/` holds no binary for the host. `npm-publish.yml`'s `build-napi` job builds them for the
six `napi.targets` (linux-gnu against glibc 2.17, `--use-napi-cross`), and the publish job lays
them out under `npm/` (`napi create-npm-dirs`, `napi artifacts`) and publishes them before the
package, which `napi pre-publish` gives them as `optionalDependencies` at its own version; none of
that is committed. The generated loader is ESM (`--esm`, the package
is `"type": "module"`), so a CommonJS Electron main loads it with `import()`, through a bundler,
or with `require()` on Node 22.12+ (`require(esm)`).

### Mobile Consumers

The mobile app repo (`filen-ts`) consumes this repo **twice**, in two different ways:

- `packages/filen-mobile/filen-rs` is a real **git submodule** (declared in `.gitmodules`,
  pointing at this repo's GitHub URL) — a separate checkout, normally detached at the
  recorded commit. Both mobile platforms build `filen-mobile-native-cache` (the Drive cache)
  from *that* checkout, via the expo prebuild plugins `plugins/withAndroidRustBuild.ts` and
  `plugins/withFileProvider.ts`, which run cargo in `<projectRoot>/filen-rs` (release,
  `-F heif-decoder`). Testing a branch on device means getting the branch into the submodule;
  landing it means a submodule pointer bump.
- `@filen/sdk-rs` — the `ubrn` (uniffi-bindgen-react-native) build of `filen-sdk-rs` that
  powers Notes/Chats and transfers — is consumed as an ordinary **published npm dependency**
  pinned in `packages/filen-mobile/package.json`. Rebuilding `filen-sdk-rs/web` locally does
  **not** affect the app unless you deliberately override that install (link/symlink it).

See the `mobile-build` skill in `.claude/skills/` for the build commands and gotchas.

### Incremental Build Note

Incremental builds for `heif-decoder` are broken due to a cmake-rs bug. If only working on SDK/types, exclude it with `--workspace --exclude heif-decoder`. Not enabling the `heif-decoder` feature is **not** enough — it is a workspace member, so a workspace-root cargo command builds it regardless.
