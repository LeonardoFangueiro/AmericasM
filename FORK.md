# This fork (LeonardoFangueiro/AmericasM)

Rules for this fork only. This file, the `ci-fork*` workflows, `repeat-test.yml`,
`.github/measure.env` and `tools/ci/fork-components.py` never go to the upstream project.

## Branches

| Branch | What it is | Rule |
|---|---|---|
| `main` | mirror of upstream `main` | never commit; sync only (GitHub "Sync fork") |
| `dev` | mirror of upstream `dev` | never commit; sync only |
| `fork-dev` | upstream `dev` + what is ours (fork CI, hardened tests, tooling) | takes upstream `dev` by merge when it moves; no history rewrites |
| `wip/<topic>` | our work in progress | from `fork-dev`; goes in through a pull request **inside this fork** (`wip/<topic>` -> `fork-dev`), then deleted |
| `pr/<topic>` | a change for the upstream project, **only on an explicit order of the owner of this fork** | from `dev`, never from `fork-dev`; deleted when the PR closes |
| `measure/<topic>` | repeated test runs (`repeat-test.yml`) | deleted right after the result |

Never create `dev/<anything>`: Git cannot hold `dev` and `dev/...` at once.

Pull requests are opened inside this fork, never against the upstream project unless the owner of this fork asks for it.

## Before any push

- Run the local gate (`prepush-gate.sh`, mirrors every CI step) and push only on `GATE: ALL PASS`.
- Never push to a branch whose CI run is still going: the new run cancels it.
- Generated files (`docs/AMERICASM_LUA_API.md`, `docs/americasm*`, `sdk/`, `API.g.cs`) are regenerated with `tools/gen-api.sh`, never edited by hand.
- Commits: conventional subjects, a body that says why; no AI attribution, no private names or addresses.

## CI in this fork

- `ci-fork.yml`: Linux and Windows, one job per component. It runs on pushes to `fork-dev` and on pull requests inside this fork (a `wip/` branch is checked through its pull request, not twice). Pull requests run only the
  components a change can affect (from `cargo metadata`); an unclaimed path runs everything.
- `ci-fork-macos.yml`: macOS alone, one job, so a missing GitHub macOS runner never holds up the rest.
- `repeat-test.yml`: push `measure/<topic>` with `.github/measure.env` to run one test N times on one OS.
- The upstream `ci.yml` stays untouched for comparison.

## Tests

- A behaviour test does not measure wall-clock time: wait for a condition with a generous cap.
- Performance limits belong to the nightly tier, in release mode.
- Every change to a test proves it still fails with the defect it guards.
- A flaky test is triaged first (timing or real bug?); only timing is fixed in the test.
