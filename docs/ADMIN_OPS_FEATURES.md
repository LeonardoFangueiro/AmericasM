# AmericasM Server Management & Configuration Operations (F16 & F19)

This document describes the architecture, security invariants, API contracts, and operational usage for:

- **F16: Visual Resource Configuration** (`crates/americasm-resources/src/config_schema.rs`, `apps/americasm-server/src/resource_config_store.rs`)
- **F19: Reliable Webhook Delivery** (`apps/americasm-server/src/webhook_queue.rs`)
- **Admin Web Panel Integration** (`apps/americasm-webpanel/src/ops_features_routes.rs`, `apps/americasm-webpanel/web/ops_features.js`)

---

## F16: Visual Resource Configuration

### Schema Format (`config_schema.toml`)

Any resource may ship a `config_schema.toml` inside its resource directory (bounded at 64 KiB, max 128 fields, symlinks rejected via `resolve_confined_path`).

Supported field types:

| Type | Constraints | Default Example |
| :--- | :--- | :--- |
| `bool` | — | `default = true` |
| `integer` | `min`, `max`, `step` | `default = 500` |
| `float` | `min`, `max`, `step` (finite only) | `default = 0.05` |
| `text` | `min_len`, `max_len`, `pattern` (`non_empty`, `alphanumeric`, `identifier`, `hex_color`, `http_url`, `no_whitespace`, `prefix:<p>`, `suffix:<s>`) | `default = "Harbor_Supply"` |
| `dropdown` | `options = ["value:Display Label", ...]` | `default = "usd"` |
| `list` | `item_kind` (`text` \| `integer`), `min_items`, `max_items`, `unique`, `item_max_len`, `allowed_items` | `default = ["downtown", "harbor"]` |

Every field also supports:

- `label` and `description`: English operator-facing text shown in the Web Panel.
- `section`: Logical grouping header (defaults to `"General"`).
- `sensitive = true | false`: Redacts the value as `"[REDACTED]"` in schema JSON, live config API views, audit logs, and change history. Submitting `"[REDACTED]"` on partial edits preserves the stored secret untouched.
- `apply = "live" | "restart_required"`: Indicates whether updates apply immediately or set a pending restart indicator until the resource restarts.
- `role = "moderator" | "admin" | "superadmin"`: Minimum admin RBAC tier required to edit or reset the field.

### Atomic Apply, Persistence, History, and Rollback

`ResourceConfigStore` persists values, revisions, snapshots, and change history in SQLite (WAL mode):

1. **Permission & Schema Validation First:** Every key in a patch is permission-checked against `ConfigActor.role` and validated against the schema before any state is mutated. A single invalid or unauthorized field rejects the entire batch with zero partial writes.
2. **Atomic Transaction + Live Hook Rollback:** SQLite writes (`resource_config_values`, `resource_config_meta`, `resource_config_history`, `resource_config_snapshots`) execute inside a `BEGIN IMMEDIATE` transaction. If `on_live_apply` returns `Err` (or storage fails), the transaction rolls back and in-memory state remains untouched.
3. **Reset to Defaults & Revision Rollback:** Administrators with sufficient role permissions may atomically reset all fields to schema defaults or restore any prior revision snapshot (including internal sensitive snapshots without ever leaking secrets to API responses or history).
4. **Bounded History:** Per-resource change history is capped at `MAX_HISTORY_PER_RESOURCE = 500` entries.

### Web Panel Endpoints (F16)

| Method & Path | Minimum Role | Description |
| :--- | :--- | :--- |
| `GET /api/ops/resource-config` | `viewer` | Lists configurable resources, or returns full redacted schema + values when `?resource=<name>` is passed |
| `GET /api/ops/resource-config/history?resource=<name>&limit=50` | `admin` | Returns redacted change history for a resource |
| `POST /api/ops/resource-config/apply` | `moderator` (server enforces per-field role) | Atomically validates and applies `{resource, reason, values}` |
| `POST /api/ops/resource-config/reset` | `admin` | Atomically resets a resource to schema defaults |
| `POST /api/ops/resource-config/rollback` | `admin` | Atomically restores a prior revision snapshot |

---

## F19: Reliable Webhook Delivery

`PersistentWebhookQueue` and `ReliableWebhookService` upgrade AmericasM's outbound `PerformHttpRequest` webhook dispatcher with durable queuing, retry reliability, and operator visibility while preserving strict SSRF and gameplay tick isolation guarantees.

### Reliability & Security Guarantees

1. **Persistent Outgoing Queue & Crash/Restart Recovery:** Deliveries and per-attempt history are persisted in SQLite WAL (`webhook_deliveries`, `webhook_attempt_history`). On startup (`PersistentWebhookQueue::open`), any row left `in_flight` by an unclean restart is automatically recovered to `retrying` so deliveries are never silently lost.
2. **Stable Delivery IDs:** Each logical delivery receives a unique `whd_<32-hex>` ID sent in `X-AmericasM-Delivery-Id` alongside `X-AmericasM-Attempt` on every attempt for downstream deduplication.
3. **Bounded Exponential Backoff & Configurable Expiration:** Retryable outcomes (`408`, `429`, `5xx`, network/timeout errors) back off exponentially (`initial_backoff_secs * 2^(attempt-1)` plus deterministic jitter) strictly bounded by `max_backoff_secs`. Permanent errors (`4xx` except `408`/`429`, `3xx` redirects, SSRF violations) move directly to `dead_letter`. Overdue deliveries automatically transition to `expired` once `expires_at_unix` passes.
4. **Queue Size Limits:** Active deliveries (`pending` + `retrying` + `in_flight`) are bounded by `max_pending_queue` (default 512, hard cap 4,096). Terminal history is pruned to `max_history_deliveries` (default 1,000).
5. **Configured Destinations Only & Double SSRF Enforcement:** URLs are validated against `allowed_hosts`, optional `configured_destinations` prefixes, standard HTTP/HTTPS ports (`80`/`443`), and forbidden IP ranges BOTH at enqueue time AND again immediately prior to every delivery attempt (including post-DNS SSRF validation with pinned IP connection and `--max-redirs 0`). Removing a host from `allowed_hosts` immediately blocks previously queued deliveries.
6. **Redacted Diagnostics:** Discord (`/api/webhooks/<id>/<token>`) and Slack (`/services/...`) path tokens, sensitive query parameters (`token`, `api_key`, `secret`, `sig`, etc.), auth headers (`Authorization`, `Cookie`, `X-Api-Key`, `*secret*`, `*token*`), and bearer strings in transport errors are strictly replaced with `[REDACTED]`.
7. **Gameplay Tick Failure Isolation:** `ReliableWebhookHandle` implements `americasm_scripting::HttpBridge` via a non-blocking bounded `mpsc::SyncSender` intake channel (`INTAKE_CHANNEL_CAPACITY = 256`). All SQLite persistence and HTTP/HTTPS network I/O run exclusively on the dedicated `americasm-webhook-reliable` background thread so remote outages never stall the 30 Hz gameplay loop.

### Web Panel Endpoints (F19)

| Method & Path | Minimum Role | Description |
| :--- | :--- | :--- |
| `GET /api/ops/webhooks?status=all&limit=100` | `admin` | Returns queue health metrics and redacted delivery list |
| `GET /api/ops/webhooks/detail?id=<delivery_id>` | `admin` | Returns redacted delivery metadata, headers, and per-attempt history |
| `POST /api/ops/webhooks/retry` | `admin` | Manually schedules a `dead_letter`, `expired`, `retrying`, or `cancelled` delivery for retry |
| `POST /api/ops/webhooks/cancel` | `admin` | Cancels a `pending` or `retrying` delivery |

---

## Web Panel UI Compliance

`apps/americasm-webpanel/web/ops_features.js` adheres strictly to `DESIGN.md` and `PRODUCT.md`:

- Strict Content Security Policy (`default-src 'self'`, zero inline scripts or styles, safe DOM APIs only via `document.createElement`, `textContent`, and `replaceChildren`).
- Zero CSS gradients and zero neon glow halos; reuses the flat industrial token palette from `style.css`.
- 100% English UI copy and clear role-based affordances.
