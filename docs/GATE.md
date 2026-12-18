# The gate: how a change reaches players

AmericasM ships a stable release only from a commit that passed the whole gate. This page says
what the gate checks, which tests run where, and the rules every change follows.

## Tiers

| Tier | When | What runs | Must be |
|---|---|---|---|
| PR | every pull request, and by hand on any branch (Actions > CI > Run workflow) | `ci.yml`: clippy with `-D warnings`, all tests on Windows (full workspace), Linux and macOS (server, CLI and shared crates), the Node runtime on Node 22 and 26, resource pack validation, generated API docs check | green before review |
| Merge | every push to `dev` and `main` | the same `ci.yml` | green; a red `dev` is fixed before anything else merges |
| Nightly | every night and by hand | `nightly.yml`: soak and load tests in release mode, with their real performance limits | watched; a red night opens an issue, it doesn't block merges |
| Live | before a stable release, on the release commit | `tools/live-gate.ps1` on the test PC: cold starts, join, a set of in-game checks, crash and session report | PASS report for the exact commit |

Every test step uses `--no-fail-fast`, so one red test binary no longer hides the others.

## Getting a change into dev

`dev` and `main` only take a commit whose CI checks are green on that exact commit (branch
protection with required checks, no bypass). For work on a branch:

1. Merge the latest `dev` into the branch and push the branch.
2. Start CI on the branch: Actions > CI > Run workflow, or
   `gh api -X POST repos/Vonsek/AmericasM/actions/workflows/ci.yml/dispatches -f ref=<branch>`.
3. When all CI jobs are green, fast-forward `dev` to that commit:
   `git push origin <sha>:dev`. If `dev` moved in the meantime, go back to step 1.

Pull requests get the same checks automatically. A merge commit made locally is a new commit
without checks, so merge `dev` into the branch first and push `dev` as a fast-forward.
Releases move `main` the same way: fast-forward to a `dev` commit that is already green; patch
notes go through `dev` first.

## Release gate

`tools/release-gate.ps1 -Version <version> -LiveReport <file>` checks one commit before it is
tagged and signed (Windows PowerShell 5.1 or PowerShell 7, from the repository root). It changes
nothing and passes only when:

1. the working tree is clean and `HEAD` is the commit to release;
2. `Cargo.toml` and the installer's version resources say `<version>`;
3. the CI workflow on that exact commit finished green (merge tier);
4. `docs/PATCH_NOTES_<version>.md` exists;
5. the tag `v<version>` doesn't exist yet, or points at this commit;
6. a live gate report for this commit says PASS (required for a stable release; a pre-release
   can pass `-NoLive` and the gate says so in its output).

A stable release goes out as soon as the gate is green. There is no fixed waiting time and no
fixed weekday.

### Live gate report format

`tools/live-gate.ps1` writes one JSON file per run. The release gate reads these keys:

```json
{
  "sha": "<full 40-character commit>",
  "version": "4.0.0",
  "result": "PASS",
  "started_utc": "2026-12-18T09:00:00Z",
  "checks": [{ "name": "cold-start-1", "result": "PASS", "detail": "" }]
}
```

`result` is `PASS` only when every check passed. Other keys are kept for people and ignored by
the gate.

## Setting the version

`tools/set-version.ps1 -Version <version>` writes the version everywhere it lives:
`Cargo.toml`, the workspace crates in `Cargo.lock`, and the installer's manifest and version
resource. Use it instead of editing by hand; the installer test and the release gate check that
all of them agree.

## Rules for every change

- **R1 Green dev.** `dev` is green on the merge tier. When it turns red, fixing it comes first.
- **R2 Promote, don't rebuild.** The commit that passed the merge tier and the live gate is the
  commit that is tagged and signed. Nothing is changed between the gate and the release.
- **R3 Never drop silently.** Anything that refuses or drops data (size limits, rate limits,
  queues) logs what it dropped and why, and the limit is documented in one place.
- **R4 Warn on slow, stop only runaway.** A slow script gets a warning with its name and time.
  Only a script that never returns is stopped.
- **R5 Everything has an owner.** Whatever a resource creates is recorded against it and removed
  when it stops.
- **R6 One source per contract.** A limit, a message format or a version lives in one place, and
  docs, client and server read it from there or are checked against it by a test.
- **R7 Say how far a feature is.** Implemented, tested automatically, tested by two real clients,
  tested under load. Patch notes only claim what was verified.
- **R8 No test, no fix.** A bug fix comes with a test that failed before the fix.
- **R9 Clean commit text.** The owner's commits (message, author, committer) and the owner's
  pull request titles and bodies carry no AI attribution (co-author lines, "generated with"
  lines, tool links, session links) and no private names. The CI job "Commit and PR text"
  checks them with `tools/ci/check-traces.sh`. Only commits authored or committed by the owner
  are checked; contributors' own commits and pull requests are never checked. Extra words to refuse live in the repository secret
  `FORBIDDEN_WORDS` (comma separated), never in the repository. Commits already in the history
  are not rewritten.

## Parallel tests

On 2026-12-17 the Linux test set passed with the default parallel test threads on a 4-core
machine in 4.6 minutes, against 13 minutes one test at a time. CI keeps `--test-threads=1` until
the merge tier has been green 20 times in a row; then the PR tier tries parallel threads on
Linux first.

## Timing tests

Tests that measure time (tick budgets, watchdog limits, frame times) run on shared CI machines
that are slower and noisier than a player's PC. In the PR and merge tiers such a test checks
behaviour with a generous bound; the real performance limit is checked in release mode in the
nightly tier. A test that fails only because the machine was busy is a broken test, not a slow
build: fix the test.

## Known flaky tests

Tests that failed on CI without a code change, with the thread that owns the fix. Remove a line
when the fix lands.

| Test | Where it failed | Seen | Cause | Owner |
|---|---|---|---|---|
| `v3_256_bot_wan_impaired_soak_exit_gates` | Linux, macOS | 9 of the last 57 red runs | debug-build tick p99 bound (160 ms) on 3-core runners | nightly tier |
| `v3_128_bot_wan_impaired_soak_exit_gates` | macOS | 18 | same, 80 ms bound | nightly tier |
| `soak_32_clients_wan_3pct_loss_100ms_rtt_jitter_reordering_and_nat_rebind` | Linux, macOS | 4 | soak timing | nightly tier |
| `r09_failed_migration_exposes_failed_state_never_fires_ready_and_retries_cleanly` | Windows, macOS, Linux | 4 | watchdog trips at load with 24 ms elapsed under a 250 ms budget | E-runtime (watchdog) |
| `slow_db_and_export_wait_do_not_double_credit_or_hide_cpu_spin` | macOS | 7 | export-wait timing; bound widened 2026-12-17, watch | E-runtime (watchdog) |
| `f07_tests_every_core_screen_launcher_and_proton_fallback_renderer_with_instant_restore` | Windows | 4 | pixel compare after Streamer Mode; caret fix 2026-12-17, watch | gate |
| `prefetch_stores_every_missing_file_in_parallel` | Windows | 1 | wall-clock limit on prefetch | gate |
| `hover_scroll_and_typing_immediately_invalidate_fingerprint` | Windows | 1 | render fingerprint timing | gate |

Fixed: `sqlite_wal_persistence_legacy_import_off_tick_latency_and_lua_isolation` (the 2 ms
watchdog stopped `mod_b` during slow first SQLite writes; the test now uses a runaway-size
budget, as it tests isolation, not speed). Fixed on `dev` already: the TypeScript error path test (Windows short temp path), the installer
version test (one version source), and the NUI workbench HTTP 400 (accepted sockets inherited
non-blocking mode on macOS).
