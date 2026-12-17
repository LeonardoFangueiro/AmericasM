# F15: Resource Conflict Detector

The Resource Conflict Detector (`americasm-cli conflicts`, integrated into `americasm-cli validate` and `americasm-cli test`) performs static script and manifest analysis across AmericasM resource sets to catch conflicting registrations and broken resource wiring before deployment or CI merge.

## Detected Conflict Classes

| Code | Kind | Severity | Description |
| --- | --- | --- | --- |
| `AM-CONF-001` | `conflicting_resource_name` | `ERROR` | Two directories (including nested `[category]` folders) declare the same `[resource].name` (exact or ASCII case-insensitive). |
| `AM-CONF-002` | `circular_dependency` | `ERROR` | Circular dependency chains in `[resource].dependencies`. Reports each detected cycle with a `resource.toml:line` for every edge. Overlapping cycles may share one diagnostic. |
| `AM-CONF-003` | `dependency_version_conflict` | `ERROR` | Missing dependencies, installed versions violating a semver range, or multiple resources declaring mutually unsatisfiable semver constraints on the same dependency. |
| `AM-CONF-004` | `duplicate_command` | `ERROR` | Duplicate command registrations (`RegisterCommand`, `Compat.RegisterCommand`, `ESX.RegisterCommand`, `QBCore.Commands.Add`) across overlapping execution sides (`server`, `client`, `shared`). |
| `AM-CONF-005` | `conflicting_keybind` | `ERROR` | Conflicting `RegisterKeyMapping` bindings sharing the same non-empty `(mapper, default_key)` pair or action command name. |
| `AM-CONF-006` | `exclusive_callback_collision` | `ERROR` | Duplicate exclusive global server RPC callback registrations (`RegisterServerCallback`, `lib.callback.register`, `ESX.RegisterServerCallback`, `QBCore.Functions.CreateCallback`, `Compat.Callback.register`). |
| `AM-CONF-007` | `missing_export` | `ERROR` | Static cross-resource `exports["res"]:Fn(...)` / `exports.res.Fn(...)` calls targeting a missing resource or an export not declared in `[exports]` or `exports("Fn", ...)` on a compatible execution side. |
| `AM-CONF-008` | `nui_registration_conflict` | `ERROR` | Multiple resources claiming exclusive `[nui].loadscreen`, exclusive `[nui].layer = "loading"` / `"chat"`, or duplicate `RegisterNUICallback` / `RegisterNuiCallback` handlers within the same resource. |
| `AM-CONF-UNK` | `unresolved_dynamic_registration` | `UNKNOWN` | Dynamically constructed registration or export call (variable, table field, concatenation, JS template interpolation `${...}`, or oversized file exceeding static scan limits) that cannot be statically resolved. |

## Shared Event Listeners vs. Genuine Conflicts

Multi-resource event subscriptions (`AddEventHandler`, `RegisterNetEvent`, `RegisterServerEvent`, `Compat.RegisterNetEvent`) are **legitimate pub/sub fan-out**, never conflicts. The detector tracks multi-resource event listeners separately under `shared_events` (visible in JSON output and via `--include-shared-events`), and never fails CI on shared listeners.

## CLI Usage

```bash
# Scan an entire server resources directory
americasm-cli conflicts ./resources

# Machine-readable JSON output for CI pipelines
americasm-cli conflicts ./resources --json

# Fail CI if any dynamic (UNKNOWN) registration is present
americasm-cli conflicts ./resources --strict-unknown

# Scan a single resource against sibling dependencies
americasm-cli conflicts ./resources/my-shop --resources-dir ./resources

# Include legitimate shared event listeners in human output
americasm-cli conflicts ./resources --include-shared-events

# Integrated validation (runs manifest, syntax, CSP, CSS lint, and conflict checks)
americasm-cli validate ./resources
```

## CI Exit Codes (`americasm-cli conflicts`)

| Exit Code | Meaning |
| --- | --- |
| `0` | Clean: zero confirmed conflicts (and within strictness policy). |
| `1` | Operational error: invalid target or `--resources-dir`, no target manifests, or a missing or unreadable target manifest or script. |
| `2` | Confirmed conflict(s) detected (`ERROR` diagnostics present). |
| `3` | Strict policy violation: zero `ERROR`s, but `--strict-unknown` failed on `UNKNOWN` findings or `--fail-on-warnings` failed on `WARNING`s. |

Target manifests and scanned Lua or JavaScript sources must be readable UTF-8. A readable manifest that fails parsing yields `UNKNOWN`, as do dynamic registrations, oversized scripts and scripts rejected by path confinement. Use `--strict-unknown` to fail on these findings. The current detector emits no `WARNING` diagnostics, so `--fail-on-warnings` alone does not change the result.

Sibling resources provide optional context. To require every resource in a directory to be readable, scan that directory as the target. An invalid explicit `--resources-dir` path always fails.

## JSON Output Schema (`schema_version = 1`)

```json
{
  "schema_version": 1,
  "resources_scanned": 2,
  "scripts_scanned": 2,
  "summary": {
    "errors": 1,
    "warnings": 0,
    "unknown": 0,
    "info": 0,
    "shared_events": 1
  },
  "diagnostics": [
    {
      "code": "AM-CONF-004",
      "kind": "duplicate_command",
      "severity": "ERROR",
      "identifier": "revive",
      "message": "duplicate command '/revive' registered 2 times across 2 resources",
      "remediation": "Rename or namespace one of the '/revive' commands ...",
      "owners": [
        {
          "resource": "alpha",
          "file": "server/main.lua",
          "line": 2,
          "side": "server",
          "detail": "RegisterCommand(\"revive\", ...)"
        }
      ]
    }
  ],
  "shared_events": []
}
```
