# AmericasM Admin Authorization Controls: Two-Person Approval (F18) & Temporary Staff Permissions (F20)

This document describes the architecture, security invariants, configuration, HTTP contracts, and operational guidance for:

1. **F18: Two-Person Admin Approval (Dual Control)** (`apps/americasm-server/src/admin_approval.rs`, `apps/americasm-webpanel/src/authz_features_routes.rs`, `apps/americasm-webpanel/web/authz_features.js`)
2. **F20: Temporary Staff Permissions** (`apps/americasm-server/src/temp_permissions.rs`, `apps/americasm-webpanel/src/authz_features_routes.rs`, `apps/americasm-webpanel/web/authz_features.js`)

---

## F18: Two-Person Admin Approval (Dual Control)

### 1. Opt-In Design & Single-Owner Compatibility

- Dual control is **disabled by default** (`ApprovalPolicyConfig::default().enabled == false`).
- Single-owner servers operate identically to prior AmericasM releases: `ApprovalManager::gate_action(...)` immediately returns `GateOutcome::ExecuteDirectly` with zero approval queue overhead and zero workflow friction.
- Server owners opt in either via startup configuration (`server.toml` / `bootstrap_policy`) or at runtime (`POST /api/approvals/policy` as `superadmin`).
- **Multi-Admin WebPanel Delegation Secret (`webpanel_delegation_token`):** Direct `AdminHttpServer` requests are pinned to `blake3(admin_api_token)` so a single token holder can never self-approve. When running `americasm-webpanel` with multiple distinct admin accounts and F18 enabled, configure the same random secret on both processes:
  - Server (`server.toml` or `server.cfg`): `webpanel_delegation_token = "<secret>"` (or env `AMERICASM_WEBPANEL_DELEGATION_TOKEN` / `AMERICASM_WEBPANEL_DELEGATION_TOKEN_FILE`)
  - WebPanel: `--delegation-token-file <path>` (or env `AMERICASM_WEBPANEL_DELEGATION_TOKEN` / `AMERICASM_WEBPANEL_DELEGATION_TOKEN_FILE`)
- Once dual control is enabled and `modify_approval_policy` is protected, disabling or weakening the active policy cannot be performed unilaterally; it creates a `Pending` proposal requiring approval from a second distinct Superadmin.

### 2. Configurable Action Policy & Cross-Interface Consistency

Protected actions (`SensitiveAction`) include:

- `ban_permanent`, `unban`, `mass_kick`
- `stop_resource`, `upload_resource`, `console_command`
- `modify_whitelist`, `modify_server_policy`, `modify_admin_account`, `modify_permissions`
- `trigger_backup`, `schedule_restart`, `modify_approval_policy`
- Validated `Custom(String)` actions (`[a-z0-9_.:-]`, 1..=64 chars)

Per-action overrides (`ActionApprovalRule`) support:
- `ttl_secs` (`30..=86_400`, default `900`)
- `required_approver_role` (`2=Moderator`, `3=Admin`, `4=Superadmin`)
- `min_approvals` (`1..=5`, default `1` second distinct approver = 2 total people)
- `require_distinct_interfaces` (optional requirement that requester and approver act via different admin interfaces)

All four admin interfaces (`webpanel`, `admin_http`, `rcon`, `ingame_admin`) evaluate the exact same `ApprovalManager::gate_action` policy engine so an operator cannot bypass dual control by switching from WebPanel to RCON or Admin HTTP.

### 3. Anti-Self-Approval (Canonical Identity Enforcement)

Self-approval is blocked across three independent defense layers:

1. **Canonical identity normalization & aliasing:** Usernames are trimmed, lowercased, and `"superadmin"` is collapsed to `"owner"` (matching `apps/americasm-webpanel/src/auth.rs`). Server owners may also link cross-interface identities (e.g., in-game Ed25519 `cta:<hex>` and WebPanel username `alice`) via `register_identity_alias` so one operator cannot self-approve across interfaces.
2. **Credential fingerprint check:** Constant-time BLAKE3 digest comparison of authenticating tokens/keys blocks self-approval even if presented through a different interface or alias.
3. **Session fingerprint check:** Blocks self-approval via the same session cookie; combined with Layer 1, opening a second browser tab/session cookie for the same user is unconditionally rejected (`ApprovalError::SelfApprovalForbidden` / HTTP `403`).
4. **No anonymous/generic approvers:** Generic names (`admin_http`, `rcon`, `system`, `unknown`, `anonymous`, `server`, `console`, `webpanel`) are rejected by `ActorContext::new`.

### 4. Cryptographic Proposal Hash Binding

Every proposal specification (`action`, `target`, `reason`, and `BTreeMap<String, String>` sorted `params`) is bound to a domain-separated, length-prefixed BLAKE3 digest:

```text
BLAKE3(
  "americasm-f18-approval-v1\0"
  || len_le64(action) || action
  || len_le64(target) || target
  || len_le64(reason) || reason
  || count_le64(params)
  || for (k, v) in sorted(params): len_le64(k) || k || len_le64(v) || v
)
```

- Length-prefixing prevents concatenation boundary collisions.
- `approve_proposal` verifies the supplied `expected_proposal_hash` in constant time.
- `amend_proposal` recomputes the hash and **immediately clears all existing approvals**, returning the proposal to `Pending`.
- `claim_for_execution` recomputes the live execution spec hash and compares it in constant time against both `record.proposal_hash` and every approver signature's `approved_hash`. Any mutation rejects execution (`ApprovalError::ProposalHashMismatch` / HTTP `409`).

### 5. Atomic Single-Execution Guarantee & Crash Recovery

- Proposal lifecycle states: `Pending -> Approved -> Executing { claim_nonce } -> Executed | ExecutionFailed`, plus terminal `Denied`, `Cancelled`, `Expired`.
- `SharedApprovalManager::execute_approved` atomically claims `Approved -> Executing` under mutex, releases the mutex while executing the side-effect closure, and installs an RAII `ExecutionPanicGuard` so a panic transitions the proposal to terminal `ExecutionFailed` (never left stuck, never replayed).
- Concurrent callers racing on the same approved proposal receive `ExecutionInProgress` or `AlreadyExecuted` (`409 Conflict`).
- `save_to_file` writes atomically (temp file + `sync_all` + `rename`). On restart (`load_from_file`), symlinks are refused, every record hash is re-verified, and any proposal saved in `Executing` recovers as terminal `ExecutionFailed("interrupted by server restart")`.

### 6. WebPanel HTTP Routes & Strict CSP UI

| Method | Path | Min Role | Purpose |
| :--- | :--- | :--- | :--- |
| `GET` | `/authz_features.js` | Public | Strict-CSP UI controller (`default-src 'self'`, zero `innerHTML`, flat tokens) |
| `GET` | `/api/approvals/policy` | Viewer | Inspect current dual-control policy |
| `POST` | `/api/approvals/policy` | Superadmin | Update policy (`200` if enabling/strengthening, `202` if weakening active policy) |
| `GET` | `/api/approvals` | Moderator | List pending and recent proposals |
| `POST` | `/api/approvals/propose` | Moderator | Submit proposal (`200 execute_directly` when disabled; `202 pending_approval` when gated) |
| `POST` | `/api/approvals/approve` | Moderator* | Approve proposal with exact `proposal_hash` (*also checks action's `required_approver_role`) |
| `POST` | `/api/approvals/deny` | Moderator* | Deny a pending proposal (non-requester only) |
| `POST` | `/api/approvals/cancel` | Requester / Superadmin | Cancel a pending or approved proposal |
| `POST` | `/api/approvals/execute` | Moderator | Atomically execute an approved proposal once with exact `proposal_hash` |
| `GET` | `/api/approvals/audit` | Admin | Inspect dual-control audit events (with secret redaction) |

---

## F20: Temporary Staff Permissions

### 1. Grant Model (Temporary Roles & Individual Permissions)

- **Temporary role grants (`TempStaffRole`):** `viewer (1)`, `moderator (2)`, or `admin (3)`. `superadmin` / `owner` is intentionally excluded at both the Rust type level and HTTP parser level so no temporary grant can ever create an owner.
- **Individual permission grants (`TempGrantKind::Permission`):** Normalized ACE permission tokens (`1..=128` printable ASCII, lowercase, no whitespace/control chars, matching `crates/americasm-scripting/src/ace.rs`), e.g. `command.kick`, `command.warn`, `admin.resmon`.
- **Bounded UTC time windows:** Every grant requires `starts_at_unix_secs < ends_at_unix_secs` with maximum duration capped at **30 days (`2_592_000` seconds)** (`TempPermError::PermanentGrantForbidden`), preventing permanent grants disguised as temporary grants.

### 2. Optional Recurring Staff Shifts (UTC)

- `RecurringShiftUtc` combines a 7-bit UTC weekday mask (`bit 0 = Mon .. bit 6 = Sun`, non-zero) with `start_minute_utc` and `end_minute_utc` (`0..1440`, distinct).
- Supports both daytime shifts (`09:00..17:00 UTC`) and overnight shifts crossing midnight UTC (`22:00..06:00 UTC`, active on the evening leg of a selected weekday and the post-midnight morning leg of the following day).
- Always bounded by the grant's outer `[starts_at_unix_secs, ends_at_unix_secs)` UTC validity window.

### 3. Mid-Session Expiration Without Logout & Execution-Time Recheck

- WebPanel `cta_session` cookies last 12 hours (`SESSION_TTL`), and in-game Ed25519 connections stay open across hours of play.
- F20 **never** bakes temporary roles into the session cookie or connection handshake state. Instead, every privileged action calls:
  - Server: `TempPermissionManager::effective_role_at`, `check_role_at`, `check_permission_at(subject, base_role, Some(&ace), object, now_utc)`
  - WebPanel: `AuthzFeaturesState::effective_role_for(identity, now_utc)` and `is_route_allowed_at(identity, required_role, required_perm, now_utc)`
- The moment `now_unix_secs >= ends_at_unix_secs`, the staff member leaves their shift window, or an admin clicks **Revoke now**, the very next action is immediately denied (`403 Forbidden`) without requiring logout, cookie rotation, or client disconnect. The staff member's permanent base role remains unaffected.

### 4. Strict Anti-Privilege-Escalation Guard

1. **No owner/superadmin/wildcard elevation:** `superadmin`, `owner`, `root`, `*`, `owner.*`, `superadmin.*`, `root.*` are unconditionally rejected (`OwnerElevationForbidden` / HTTP `403`).
2. **No permanent grants:** `ends_at == 0`, `ends_at <= starts_at`, or `ends_at - starts_at > 30 days` rejected.
3. **No self-granting:** Granter cannot grant temporary permissions to themselves (checked after canonical normalization, `"superadmin" -> "owner"` collapse, and `identity_aliases` resolution).
4. **No temporary-to-temporary laundering:** Staff whose elevated authority comes only from an active temporary grant (`is_temporary_authority == true` or permanent `identity.role < AdminRole::Admin`) cannot mint or revoke temporary grants for anyone else.
5. **Strict granter permission subsumption:** Non-Superadmin permanent Admins can only grant permissions they permanently hold (`granter_subsumes_permission`); widening `command.kick` to `command.*` or granting `admin.accounts*` / `admin.approval_policy*` / `ace.*` is blocked.
6. **Explicit ACE deny precedence:** Explicit `deny` rules in `AceEngine` always override temporary `allow` grants (fail-closed).

### 5. Persistence Across Restart & Audit Logging

- Atomic persistence (`TempPermissionManager::save_to_file` / `load_from_file`) writes via CSPRNG temp file + `sync_all` + `rename` (mode `0600` on Unix), refuses symlinks, bounds read size (`2 MiB`), and re-validates every grant on reload (rejecting tampered owner/wildcard/self-grant/over-duration rows).
- Audit trail records `temp_grant_created`, `temp_grant_revoked`, `temp_grant_expired`, and `temp_grant_escalation_blocked` with secret redaction.

### 6. WebPanel HTTP Routes for F20

| Method | Path | Min Permanent Role | Purpose |
| :--- | :--- | :--- | :--- |
| `GET` | `/api/temp-permissions` | Viewer (self) / Admin (all) | List temporary grants with live UTC status |
| `POST` | `/api/temp-permissions/grant` | Permanent Admin / Superadmin | Create bounded UTC role or permission grant (anti-escalation enforced) |
| `POST` | `/api/temp-permissions/revoke` | Permanent Admin / Superadmin | Immediately revoke an active or scheduled grant |
| `POST` | `/api/temp-permissions/check` | Viewer | Live execution-time effective role & permission recheck |
| `GET` | `/api/temp-permissions/audit` | Permanent Admin | Inspect temporary permission audit log |
