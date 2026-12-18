//! Comprehensive integration tests for F16 (Visual Resource Configuration) and
//! F19 (Reliable Webhook Delivery).

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use americasm_resources::{
    CONFIG_SCHEMA_FILENAME, ConfigAdminRole, ConfigApplyMode, ConfigValue, REDACTED_VALUE,
    ResourceConfigSchema, parse_config_schema_toml,
};
use americasm_server::{
    ConfigActor, ConfigStoreError, ResourceConfigStore, parse_config_patch_json,
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

fn unique_temp_dir(prefix: &str) -> PathBuf {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("americasm_{prefix}_{pid}_{n}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

const ECONOMY_SCHEMA_TOML: &str = r#"
[schema]
version = 1
description = "Server economy and shop configuration"

[[fields]]
key = "enabled"
label = "Economy Enabled"
description = "Enable player balances and shop transactions"
section = "General"
type = "bool"
default = true
apply = "live"
role = "admin"

[[fields]]
key = "starting_cash"
label = "Starting Cash"
description = "Cash granted on first character creation"
section = "Balances"
type = "integer"
default = 500
min = 0
max = 100000
step = 50
apply = "live"
role = "admin"

[[fields]]
key = "tax_rate"
label = "Sales Tax Rate"
description = "Tax applied to shop purchases"
section = "Balances"
type = "float"
default = 0.05
min = 0.0
max = 0.5
step = 0.01
apply = "live"
role = "admin"

[[fields]]
key = "shop_banner"
label = "Shop Banner"
description = "Displayed above the shop catalog"
section = "Display"
type = "text"
default = "Harbor_Supply"
min_len = 3
max_len = 32
pattern = "identifier"
apply = "live"
role = "moderator"

[[fields]]
key = "ledger_api_key"
label = "External Ledger API Key"
description = "Secret bearer key for server-side ledger export"
section = "Security"
type = "text"
default = "initial-secret-token-0001"
min_len = 8
max_len = 128
pattern = "no_whitespace"
sensitive = true
apply = "restart_required"
role = "superadmin"

[[fields]]
key = "currency"
label = "Currency Format"
description = "Display currency format"
section = "Display"
type = "dropdown"
default = "usd"
options = ["usd:US Dollar", "eur:Euro", "credits:Credits"]
apply = "live"
role = "moderator"

[[fields]]
key = "active_districts"
label = "Active Shop Districts"
description = "District identifiers with open shops"
section = "World"
type = "list"
item_kind = "text"
default = ["downtown", "harbor"]
min_items = 1
max_items = 4
unique = true
item_max_len = 24
allowed_items = ["downtown", "harbor", "airport", "industrial", "midtown"]
apply = "restart_required"
role = "admin"
"#;

#[test]
fn f16_load_from_resource_dir_and_validate_all_types() {
    let dir = unique_temp_dir("f16_load");
    let schema_path = dir.join(CONFIG_SCHEMA_FILENAME);
    fs::write(&schema_path, ECONOMY_SCHEMA_TOML).expect("write schema");

    let schema = ResourceConfigSchema::load_from_resource_dir("americasm-economy", &dir)
        .expect("load schema")
        .expect("schema present");
    assert_eq!(schema.fields.len(), 7);
    assert_eq!(schema.resource, "americasm-economy");

    // Verify all 6 types validate correctly and reject out-of-range/invalid inputs.
    assert!(schema.validate_value("enabled", &ConfigValue::Bool(false)).is_ok());
    assert!(schema.validate_value("starting_cash", &ConfigValue::Integer(1500)).is_ok());
    assert!(schema.validate_value("starting_cash", &ConfigValue::Integer(1525)).is_err());
    assert!(schema.validate_value("starting_cash", &ConfigValue::Integer(200_000)).is_err());
    assert!(schema.validate_value("tax_rate", &ConfigValue::Float(0.25)).is_ok());
    assert!(schema.validate_value("tax_rate", &ConfigValue::Float(-0.1)).is_err());
    assert!(schema.validate_value("tax_rate", &ConfigValue::Float(f64::INFINITY)).is_err());
    assert!(schema.validate_value("shop_banner", &ConfigValue::Text("Bad Space!".into())).is_err());
    assert!(schema.validate_value("currency", &ConfigValue::Dropdown("eur".into())).is_ok());
    assert!(schema.validate_value("currency", &ConfigValue::Dropdown("jpy".into())).is_err());
    assert!(
        schema
            .validate_value(
                "active_districts",
                &ConfigValue::List(vec!["downtown".into(), "airport".into()])
            )
            .is_ok()
    );
    assert!(
        schema
            .validate_value(
                "active_districts",
                &ConfigValue::List(vec!["downtown".into(), "unknown_zone".into()])
            )
            .is_err()
    );
    assert!(
        schema
            .validate_value(
                "active_districts",
                &ConfigValue::List(vec!["downtown".into(), "downtown".into()])
            )
            .is_err()
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn f16_sensitive_redaction_and_sentinel_preservation() {
    let schema = parse_config_schema_toml("americasm-economy", ECONOMY_SCHEMA_TOML).unwrap();
    let mut store = ResourceConfigStore::open_in_memory().unwrap();
    store.register_schema(schema).unwrap();

    // Initial API view must NEVER contain the sensitive default.
    let initial_json = store.get_redacted_config_json("americasm-economy").unwrap();
    assert!(!initial_json.contains("initial-secret-token-0001"));
    assert!(initial_json.contains(REDACTED_VALUE));

    let owner = ConfigActor::new("owner", ConfigAdminRole::Superadmin);

    // Update the sensitive value to a new secret.
    let mut patch = BTreeMap::new();
    patch.insert(
        "ledger_api_key".to_owned(),
        ConfigValue::Text("super-secret-prod-9999".to_owned()),
    );
    let outcome = store
        .apply_patch("americasm-economy", &owner, &patch, "Rotate ledger key")
        .unwrap();
    assert_eq!(outcome.revision, 1);
    assert!(outcome.restart_required);
    assert_eq!(outcome.restart_required_keys, vec!["ledger_api_key"]);

    // Runtime values hold the real secret, while API view & history strictly redact both old & new.
    let runtime = store.runtime_values("americasm-economy").unwrap();
    assert_eq!(
        runtime.get("ledger_api_key"),
        Some(&ConfigValue::Text("super-secret-prod-9999".to_owned()))
    );
    let redacted_json = store.get_redacted_config_json("americasm-economy").unwrap();
    assert!(!redacted_json.contains("super-secret-prod-9999"));
    assert!(!redacted_json.contains("initial-secret-token-0001"));

    let history_json = store.history_json("americasm-economy", 10).unwrap();
    assert!(!history_json.contains("super-secret-prod-9999"));
    assert!(!history_json.contains("initial-secret-token-0001"));
    assert!(history_json.contains(REDACTED_VALUE));

    // Submitting `[REDACTED]` alongside another field preserves the stored secret!
    let mut mixed_patch = BTreeMap::new();
    mixed_patch.insert(
        "ledger_api_key".to_owned(),
        ConfigValue::Text(REDACTED_VALUE.to_owned()),
    );
    mixed_patch.insert("starting_cash".to_owned(), ConfigValue::Integer(1000));
    let out2 = store
        .apply_patch("americasm-economy", &owner, &mixed_patch, "Bump cash")
        .unwrap();
    assert_eq!(out2.changed_keys, vec!["starting_cash"]);
    assert!(!out2.restart_required);
    assert_eq!(
        store.runtime_values("americasm-economy").unwrap().get("ledger_api_key"),
        Some(&ConfigValue::Text("super-secret-prod-9999".to_owned()))
    );
}

#[test]
fn f16_live_vs_restart_required_indicators_and_permission_enforcement() {
    let schema = parse_config_schema_toml("americasm-economy", ECONOMY_SCHEMA_TOML).unwrap();
    let mut store = ResourceConfigStore::open_in_memory().unwrap();
    store.register_schema(schema).unwrap();

    let moderator = ConfigActor::new("mod_alex", ConfigAdminRole::Moderator);
    let admin = ConfigActor::new("admin_sam", ConfigAdminRole::Admin);

    // Moderator can edit moderator-level field (`currency`).
    let mut mod_ok = BTreeMap::new();
    mod_ok.insert("currency".to_owned(), ConfigValue::Dropdown("eur".to_owned()));
    let r1 = store
        .apply_patch("americasm-economy", &moderator, &mod_ok, "Switch display")
        .unwrap();
    assert_eq!(r1.live_applied_keys, vec!["currency"]);
    assert!(!r1.restart_required);
    assert!(store.pending_restart_keys("americasm-economy").unwrap().is_empty());

    // Moderator denied on admin-level field (`starting_cash`).
    let mut mod_denied = BTreeMap::new();
    mod_denied.insert("starting_cash".to_owned(), ConfigValue::Integer(2000));
    let err = store
        .apply_patch("americasm-economy", &moderator, &mod_denied, "Try escalate")
        .unwrap_err();
    assert!(matches!(
        err,
        ConfigStoreError::PermissionDenied {
            required: ConfigAdminRole::Admin,
            actual: ConfigAdminRole::Moderator,
            ..
        }
    ));

    // Admin denied on superadmin-level field (`ledger_api_key`).
    let mut admin_denied = BTreeMap::new();
    admin_denied.insert("starting_cash".to_owned(), ConfigValue::Integer(2000));
    admin_denied.insert("ledger_api_key".to_owned(), ConfigValue::Text("new-secret-12345".into()));
    let err2 = store
        .apply_patch("americasm-economy", &admin, &admin_denied, "Try secret")
        .unwrap_err();
    assert!(matches!(
        err2,
        ConfigStoreError::PermissionDenied {
            required: ConfigAdminRole::Superadmin,
            actual: ConfigAdminRole::Admin,
            ..
        }
    ));
    // All-or-nothing: `starting_cash` must remain untouched at 500!
    assert_eq!(
        store.runtime_values("americasm-economy").unwrap().get("starting_cash"),
        Some(&ConfigValue::Integer(500))
    );

    // Admin modifies a restart_required field (`active_districts`) -> pending_restart set until cleared.
    let mut restart_patch = BTreeMap::new();
    restart_patch.insert(
        "active_districts".to_owned(),
        ConfigValue::List(vec!["downtown".into(), "midtown".into()]),
    );
    let r2 = store
        .apply_patch("americasm-economy", &admin, &restart_patch, "Add midtown")
        .unwrap();
    assert!(r2.restart_required);
    assert_eq!(
        store.pending_restart_keys("americasm-economy").unwrap(),
        vec!["active_districts"]
    );
    assert!(store.mark_resource_restarted("americasm-economy"));
    assert!(store.pending_restart_keys("americasm-economy").unwrap().is_empty());
}

#[test]
fn f16_atomic_all_or_nothing_apply_and_rollback_on_live_hook_failure() {
    let dir = unique_temp_dir("f16_rollback");
    let db_path = dir.join("config.sqlite");
    let schema = parse_config_schema_toml("americasm-economy", ECONOMY_SCHEMA_TOML).unwrap();

    let mut store = ResourceConfigStore::open(&db_path).unwrap();
    store.register_schema(schema.clone()).unwrap();
    let admin = ConfigActor::new("admin_sam", ConfigAdminRole::Admin);

    // 1. Multi-field patch with 1 valid + 1 invalid field must apply ZERO fields.
    let mut bad_patch = BTreeMap::new();
    bad_patch.insert("starting_cash".to_owned(), ConfigValue::Integer(5000));
    bad_patch.insert("tax_rate".to_owned(), ConfigValue::Float(0.99)); // exceeds max 0.5
    assert!(matches!(
        store.apply_patch("americasm-economy", &admin, &bad_patch, "Bad batch"),
        Err(ConfigStoreError::ValidationFailed(_))
    ));
    assert_eq!(store.revision("americasm-economy").unwrap(), 0);
    assert_eq!(
        store.runtime_values("americasm-economy").unwrap().get("starting_cash"),
        Some(&ConfigValue::Integer(500))
    );

    // 2. Valid multi-field patch whose live-apply runtime hook fails MUST roll back both SQLite and memory.
    let mut good_patch = BTreeMap::new();
    good_patch.insert("starting_cash".to_owned(), ConfigValue::Integer(2500));
    good_patch.insert("tax_rate".to_owned(), ConfigValue::Float(0.12));
    good_patch.insert(
        "active_districts".to_owned(),
        ConfigValue::List(vec!["airport".into()]),
    );
    let err = store
        .apply_patch_with_hook(
            "americasm-economy",
            &admin,
            &good_patch,
            "Failing runtime reload",
            |_res, _vals| Err("Lua VM rejected live config reload".to_owned()),
        )
        .unwrap_err();
    assert!(matches!(err, ConfigStoreError::ApplyFailedRolledBack(_)));

    // Verify in-memory state rolled back cleanly.
    assert_eq!(store.revision("americasm-economy").unwrap(), 0);
    assert_eq!(
        store.runtime_values("americasm-economy").unwrap().get("starting_cash"),
        Some(&ConfigValue::Integer(500))
    );
    assert_eq!(
        store.runtime_values("americasm-economy").unwrap().get("active_districts"),
        Some(&ConfigValue::List(vec!["downtown".into(), "harbor".into()]))
    );
    assert!(store.list_history("americasm-economy", 10).unwrap().is_empty());

    // Reopen from disk to prove SQLite rolled back completely too!
    drop(store);
    let mut reopened = ResourceConfigStore::open(&db_path).unwrap();
    reopened.register_schema(schema).unwrap();
    assert_eq!(reopened.revision("americasm-economy").unwrap(), 0);
    assert_eq!(
        reopened.runtime_values("americasm-economy").unwrap().get("starting_cash"),
        Some(&ConfigValue::Integer(500))
    );
    assert!(reopened.list_history("americasm-economy", 10).unwrap().is_empty());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn f16_persistence_across_restart_revision_rollback_and_reset_to_defaults() {
    let dir = unique_temp_dir("f16_persist");
    let db_path = dir.join("config.sqlite");
    let schema = parse_config_schema_toml("americasm-economy", ECONOMY_SCHEMA_TOML).unwrap();
    let owner = ConfigActor::new("owner", ConfigAdminRole::Superadmin);

    {
        let mut store = ResourceConfigStore::open(&db_path).unwrap();
        store.register_schema(schema.clone()).unwrap();

        let mut p1 = BTreeMap::new();
        p1.insert("starting_cash".to_owned(), ConfigValue::Integer(1200));
        p1.insert("ledger_api_key".to_owned(), ConfigValue::Text("secret-rev-1-xyz".into()));
        let o1 = store.apply_patch("americasm-economy", &owner, &p1, "Rev 1").unwrap();
        assert_eq!(o1.revision, 1);

        let mut p2 = BTreeMap::new();
        p2.insert("starting_cash".to_owned(), ConfigValue::Integer(3000));
        p2.insert("ledger_api_key".to_owned(), ConfigValue::Text("secret-rev-2-xyz".into()));
        let o2 = store.apply_patch("americasm-economy", &owner, &p2, "Rev 2").unwrap();
        assert_eq!(o2.revision, 2);
    }

    // Simulate server restart: reopen DB and re-register schema.
    let mut store = ResourceConfigStore::open(&db_path).unwrap();
    store.register_schema(schema).unwrap();
    assert_eq!(store.revision("americasm-economy").unwrap(), 2);
    assert_eq!(
        store.runtime_values("americasm-economy").unwrap().get("starting_cash"),
        Some(&ConfigValue::Integer(3000))
    );
    assert_eq!(
        store.runtime_values("americasm-economy").unwrap().get("ledger_api_key"),
        Some(&ConfigValue::Text("secret-rev-2-xyz".into()))
    );

    // Roll back to revision 1: restores both starting_cash AND secret-rev-1-xyz cleanly!
    let rb = store
        .rollback_to_revision_with_hook("americasm-economy", &owner, 1, "Revert rev 2", |_, _| Ok(()))
        .unwrap();
    assert_eq!(rb.revision, 3);
    assert_eq!(
        store.runtime_values("americasm-economy").unwrap().get("starting_cash"),
        Some(&ConfigValue::Integer(1200))
    );
    assert_eq!(
        store.runtime_values("americasm-economy").unwrap().get("ledger_api_key"),
        Some(&ConfigValue::Text("secret-rev-1-xyz".into()))
    );

    // Reset to defaults: restores all defaults atomically and logs change history.
    let rst = store
        .reset_to_defaults_with_hook("americasm-economy", &owner, None, "Factory reset", |_, _| Ok(()))
        .unwrap();
    assert_eq!(rst.revision, 4);
    assert_eq!(
        store.runtime_values("americasm-economy").unwrap().get("starting_cash"),
        Some(&ConfigValue::Integer(500))
    );
    assert_eq!(
        store.runtime_values("americasm-economy").unwrap().get("ledger_api_key"),
        Some(&ConfigValue::Text("initial-secret-token-0001".into()))
    );

    let history = store.list_history("americasm-economy", 10).unwrap();
    assert_eq!(history.len(), 4);
    assert_eq!(history[0].revision, 4);
    assert_eq!(history[0].reason, "Factory reset");
    // Ensure sensitive values in history are NEVER exposed across any revision.
    for rec in &history {
        for diff in &rec.diffs {
            if diff.sensitive {
                assert_eq!(diff.old_display, REDACTED_VALUE);
                assert_eq!(diff.new_display, REDACTED_VALUE);
            }
        }
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn f16_json_patch_parser_handles_all_types() {
    let schema = parse_config_schema_toml("americasm-economy", ECONOMY_SCHEMA_TOML).unwrap();
    let json = r#"{
        "enabled": false,
        "starting_cash": 1500,
        "tax_rate": 0.15,
        "shop_banner": "Downtown_Market",
        "ledger_api_key": "[REDACTED]",
        "currency": "credits",
        "active_districts": ["downtown", "airport"]
    }"#;
    let patch = parse_config_patch_json(&schema, json).expect("valid json patch");
    assert_eq!(patch.get("enabled"), Some(&ConfigValue::Bool(false)));
    assert_eq!(patch.get("starting_cash"), Some(&ConfigValue::Integer(1500)));
    assert_eq!(patch.get("tax_rate"), Some(&ConfigValue::Float(0.15)));
    assert_eq!(
        patch.get("shop_banner"),
        Some(&ConfigValue::Text("Downtown_Market".to_owned()))
    );
    assert_eq!(
        patch.get("currency"),
        Some(&ConfigValue::Dropdown("credits".to_owned()))
    );
    assert_eq!(
        patch.get("active_districts"),
        Some(&ConfigValue::List(vec!["downtown".into(), "airport".into()]))
    );
    assert_eq!(
        schema.field("active_districts").unwrap().apply_mode,
        ConfigApplyMode::RestartRequired
    );
}

// ============================================================================
// F19: Reliable Webhook Delivery Tests
// ============================================================================

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use americasm_scripting::HttpBridge;
use americasm_server::{
    AttemptOutcome, DeliveryStatus, EnqueueWebhookRequest, OutboundWebhookRequest,
    PersistentWebhookQueue, ReliableWebhookService, TransportOutcome, WebhookQueueError,
    WebhookQueuePolicy, WebhookTransport,
};

struct ScriptedTransport {
    outcomes: Mutex<Vec<TransportOutcome>>,
    seen: Mutex<Vec<(String, u32)>>,
}

impl ScriptedTransport {
    fn new(outcomes: Vec<TransportOutcome>) -> Self {
        Self {
            outcomes: Mutex::new(outcomes),
            seen: Mutex::new(Vec::new()),
        }
    }

    fn seen_calls(&self) -> Vec<(String, u32)> {
        self.seen.lock().unwrap().clone()
    }
}

impl WebhookTransport for ScriptedTransport {
    fn deliver(&self, req: &OutboundWebhookRequest) -> TransportOutcome {
        self.seen
            .lock()
            .unwrap()
            .push((req.delivery_id.clone(), req.attempt_no));
        let mut q = self.outcomes.lock().unwrap();
        if q.is_empty() {
            TransportOutcome::HttpStatus(200)
        } else {
            q.remove(0)
        }
    }
}

fn test_webhook_policy() -> WebhookQueuePolicy {
    WebhookQueuePolicy {
        allowed_hosts: vec!["hooks.example.com".to_owned(), "discord.com".to_owned()],
        configured_destinations: Vec::new(),
        max_pending_queue: 32,
        max_history_deliveries: 100,
        max_attempts: 5,
        initial_backoff_secs: 4,
        max_backoff_secs: 20,
        default_ttl_secs: 600,
        jitter_pct: 15,
    }
}

#[test]
fn f19_temp_failures_bounded_exponential_backoff_and_eventual_recovery() {
    let policy = test_webhook_policy();
    let mut now = 1_700_000_000u64;
    let mut queue = PersistentWebhookQueue::open_in_memory(policy.clone(), now).unwrap();

    let id = queue
        .enqueue(
            EnqueueWebhookRequest {
                resource: "americasm-admin-menu".to_owned(),
                url: "https://hooks.example.com/events".to_owned(),
                method: "POST".to_owned(),
                body: r#"{"event":"ban"}"#.to_owned(),
                headers: vec![("X-Event".to_owned(), "ban".to_owned())],
                ttl_secs: None,
            },
            now,
        )
        .unwrap();
    assert!(id.starts_with("whd_"));

    let transport = ScriptedTransport::new(vec![
        TransportOutcome::HttpStatus(503),
        TransportOutcome::HttpStatus(429),
        TransportOutcome::TransientError("connection timed out".to_owned()),
        TransportOutcome::HttpStatus(204),
    ]);

    // Attempt 1 -> 503 -> retrying with bounded backoff
    assert_eq!(queue.process_due(&transport, now, 4).unwrap(), 1);
    let d1 = queue.get_delivery(&id).unwrap().unwrap();
    assert_eq!(d1.status, DeliveryStatus::Retrying);
    assert_eq!(d1.attempts, 1);
    let delay1 = d1.next_attempt_at_unix - now;
    assert!((4..=20).contains(&delay1), "delay1={delay1}");

    // Not due before next_attempt_at_unix
    assert_eq!(queue.process_due(&transport, now + delay1 - 1, 4).unwrap(), 0);

    // Attempt 2 -> 429 -> larger backoff, still bounded <= max_backoff_secs (20)
    now = d1.next_attempt_at_unix;
    assert_eq!(queue.process_due(&transport, now, 4).unwrap(), 1);
    let d2 = queue.get_delivery(&id).unwrap().unwrap();
    assert_eq!(d2.status, DeliveryStatus::Retrying);
    assert_eq!(d2.attempts, 2);
    let delay2 = d2.next_attempt_at_unix - now;
    assert!((8..=20).contains(&delay2), "delay2={delay2}");

    // Attempt 3 -> transient network error -> capped at <= max_backoff_secs (20)
    now = d2.next_attempt_at_unix;
    assert_eq!(queue.process_due(&transport, now, 4).unwrap(), 1);
    let d3 = queue.get_delivery(&id).unwrap().unwrap();
    assert_eq!(d3.status, DeliveryStatus::Retrying);
    let delay3 = d3.next_attempt_at_unix - now;
    assert!((16..=20).contains(&delay3), "delay3={delay3}");

    // Attempt 4 -> 204 -> Delivered!
    now = d3.next_attempt_at_unix;
    assert_eq!(queue.process_due(&transport, now, 4).unwrap(), 1);
    let d4 = queue.get_delivery(&id).unwrap().unwrap();
    assert_eq!(d4.status, DeliveryStatus::Delivered);
    assert_eq!(d4.attempts, 4);
    assert_eq!(d4.last_http_status, Some(204));

    // Verify stable delivery ID and sequential attempt numbers sent on every attempt.
    assert_eq!(
        transport.seen_calls(),
        vec![
            (id.clone(), 1),
            (id.clone(), 2),
            (id.clone(), 3),
            (id.clone(), 4),
        ]
    );
    let history = queue.attempt_history(&id, 10).unwrap();
    assert_eq!(history.len(), 4);
    assert_eq!(history[0].attempt_no, 4);
    assert_eq!(history[0].outcome, AttemptOutcome::Delivered);
    assert_eq!(history[3].attempt_no, 1);
    assert_eq!(history[3].outcome, AttemptOutcome::RetryableError);
}

#[test]
fn f19_restart_recovery_persists_queue_and_recovers_in_flight_deliveries() {
    let dir = unique_temp_dir("f19_restart");
    let db_path = dir.join("webhooks.sqlite");
    let policy = test_webhook_policy();
    let t0 = 1_700_001_000u64;

    let (id_retrying, id_crashed_inflight) = {
        let mut q = PersistentWebhookQueue::open(&db_path, policy.clone(), t0).unwrap();
        let id1 = q
            .enqueue(
                EnqueueWebhookRequest {
                    resource: "americasm-economy".to_owned(),
                    url: "https://hooks.example.com/a".to_owned(),
                    method: "POST".to_owned(),
                    body: r#"{"n":1}"#.to_owned(),
                    headers: vec![],
                    ttl_secs: None,
                },
                t0,
            )
            .unwrap();
        let id2 = q
            .enqueue(
                EnqueueWebhookRequest {
                    resource: "americasm-economy".to_owned(),
                    url: "https://hooks.example.com/b".to_owned(),
                    method: "POST".to_owned(),
                    body: r#"{"n":2}"#.to_owned(),
                    headers: vec![],
                    ttl_secs: None,
                },
                t0,
            )
            .unwrap();

        // Fail id1 once so it enters retrying state in SQLite.
        let fail_once = ScriptedTransport::new(vec![TransportOutcome::HttpStatus(502)]);
        assert_eq!(q.process_due(&fail_once, t0, 1).unwrap(), 1);
        assert_eq!(
            q.get_delivery(&id1).unwrap().unwrap().status,
            DeliveryStatus::Retrying
        );
        (id1, id2)
    };

    // Simulate an unclean process crash while `id_crashed_inflight` was mid-flight!
    {
        let raw_conn = rusqlite::Connection::open(&db_path).unwrap();
        raw_conn
            .execute(
                "UPDATE webhook_deliveries SET status = 'in_flight', attempts = 1 WHERE delivery_id = ?1",
                rusqlite::params![&id_crashed_inflight],
            )
            .unwrap();
    }

    // Reopen queue after restart: in_flight row MUST be recovered to retrying and delivered!
    let t1 = t0 + 30;
    let mut reopened = PersistentWebhookQueue::open(&db_path, policy, t1).unwrap();
    assert_eq!(
        reopened.get_delivery(&id_crashed_inflight).unwrap().unwrap().status,
        DeliveryStatus::Retrying
    );
    let ok_transport = ScriptedTransport::new(vec![
        TransportOutcome::HttpStatus(200),
        TransportOutcome::HttpStatus(200),
    ]);
    assert_eq!(reopened.process_due(&ok_transport, t1, 10).unwrap(), 2);
    assert_eq!(
        reopened.get_delivery(&id_retrying).unwrap().unwrap().status,
        DeliveryStatus::Delivered
    );
    assert_eq!(
        reopened.get_delivery(&id_crashed_inflight).unwrap().unwrap().status,
        DeliveryStatus::Delivered
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn f19_expiration_manual_retry_queue_limits_and_cancel() {
    let mut policy = test_webhook_policy();
    policy.max_pending_queue = 2;
    policy.max_attempts = 2;
    let t0 = 1_700_002_000u64;
    let mut q = PersistentWebhookQueue::open_in_memory(policy, t0).unwrap();

    let id1 = q
        .enqueue(
            EnqueueWebhookRequest {
                resource: "res-a".to_owned(),
                url: "https://hooks.example.com/1".to_owned(),
                method: "POST".to_owned(),
                body: "{}".to_owned(),
                headers: vec![],
                ttl_secs: Some(15),
            },
            t0,
        )
        .unwrap();
    let id2 = q
        .enqueue(
            EnqueueWebhookRequest {
                resource: "res-a".to_owned(),
                url: "https://hooks.example.com/2".to_owned(),
                method: "POST".to_owned(),
                body: "{}".to_owned(),
                headers: vec![],
                ttl_secs: Some(300),
            },
            t0,
        )
        .unwrap();

    // Queue size limit (2) rejects 3rd active delivery!
    let full_err = q
        .enqueue(
            EnqueueWebhookRequest {
                resource: "res-a".to_owned(),
                url: "https://hooks.example.com/3".to_owned(),
                method: "POST".to_owned(),
                body: "{}".to_owned(),
                headers: vec![],
                ttl_secs: None,
            },
            t0,
        )
        .unwrap_err();
    assert!(matches!(
        full_err,
        WebhookQueueError::QueueFull { active: 2, limit: 2 }
    ));

    // Cancel id2 cleanly.
    let cancelled = q.cancel_delivery(&id2, t0 + 1).unwrap();
    assert_eq!(cancelled.status, DeliveryStatus::Cancelled);

    // Advance past id1's 15s expiration -> automatically expires.
    let expired_count = q.expire_overdue(t0 + 20).unwrap();
    assert_eq!(expired_count, 1);
    assert_eq!(
        q.get_delivery(&id1).unwrap().unwrap().status,
        DeliveryStatus::Expired
    );

    // Manual retry revives expired delivery with fresh TTL and delivers cleanly.
    let retried = q.manual_retry(&id1, t0 + 25, Some(120)).unwrap();
    assert_eq!(retried.status, DeliveryStatus::Retrying);
    assert!(retried.expires_at_unix >= t0 + 145);

    let ok_t = ScriptedTransport::new(vec![TransportOutcome::HttpStatus(200)]);
    assert_eq!(q.process_due(&ok_t, t0 + 25, 4).unwrap(), 1);
    assert_eq!(
        q.get_delivery(&id1).unwrap().unwrap().status,
        DeliveryStatus::Delivered
    );

    // Refuses duplicate manual retry of an already-delivered webhook.
    assert!(matches!(
        q.manual_retry(&id1, t0 + 30, None),
        Err(WebhookQueueError::InvalidState(_))
    ));
}

#[test]
fn f19_ssrf_guard_configured_destinations_only_and_policy_revocation() {
    let mut policy = test_webhook_policy();
    policy.configured_destinations = vec!["https://hooks.example.com/allowed/".to_owned()];
    let t0 = 1_700_003_000u64;
    let mut q = PersistentWebhookQueue::open_in_memory(policy.clone(), t0).unwrap();

    // Forbidden SSRF & unconfigured destinations rejected at enqueue time.
    for bad_url in [
        "http://127.0.0.1/admin",
        "http://169.254.169.254/latest/meta-data/",
        "http://[::ffff:127.0.0.1]/secret",
        "https://hooks.example.com:8080/allowed/x",
        "https://hooks.example.com/other/path",
        "https://evil.invalid/allowed/x",
    ] {
        let err = q
            .enqueue(
                EnqueueWebhookRequest {
                    resource: "res".to_owned(),
                    url: bad_url.to_owned(),
                    method: "POST".to_owned(),
                    body: "{}".to_owned(),
                    headers: vec![],
                    ttl_secs: None,
                },
                t0,
            )
            .unwrap_err();
        assert!(
            matches!(err, WebhookQueueError::PolicyRejected(_)),
            "expected PolicyRejected for {bad_url}, got {err:?}"
        );
    }

    // Valid configured destination enqueues cleanly...
    let id = q
        .enqueue(
            EnqueueWebhookRequest {
                resource: "res".to_owned(),
                url: "https://hooks.example.com/allowed/events".to_owned(),
                method: "POST".to_owned(),
                body: "{}".to_owned(),
                headers: vec![],
                ttl_secs: None,
            },
            t0,
        )
        .unwrap();

    // ...then admin revokes allowed_hosts BEFORE delivery -> blocked at attempt time, never sent!
    let mut revoked = policy;
    revoked.allowed_hosts.clear();
    q.set_policy(revoked);

    let transport = ScriptedTransport::new(vec![TransportOutcome::HttpStatus(200)]);
    assert_eq!(q.process_due(&transport, t0, 4).unwrap(), 1);
    assert!(transport.seen_calls().is_empty(), "revoked host must never be contacted");
    let view = q.get_delivery(&id).unwrap().unwrap();
    assert_eq!(view.status, DeliveryStatus::DeadLetter);
    let attempts = q.attempt_history(&id, 5).unwrap();
    assert_eq!(attempts[0].outcome, AttemptOutcome::SsrfBlocked);
}

#[test]
fn f19_redacted_diagnostics_never_leak_secrets() {
    let t0 = 1_700_004_000u64;
    let mut q = PersistentWebhookQueue::open_in_memory(test_webhook_policy(), t0).unwrap();

    let discord_secret = "discord_super_secret_token_ABC123";
    let query_secret = "query_secret_XYZ789";
    let bearer_secret = "bearer_secret_TOKEN999";
    let hmac_secret = "hmac_signing_key_555";

    let id = q
        .enqueue(
            EnqueueWebhookRequest {
                resource: "americasm-admin-menu".to_owned(),
                url: format!(
                    "https://discord.com/api/webhooks/123456789/{discord_secret}?api_key={query_secret}&wait=true"
                ),
                method: "POST".to_owned(),
                body: r#"{"content":"audit"}"#.to_owned(),
                headers: vec![
                    ("Authorization".to_owned(), format!("Bearer {bearer_secret}")),
                    ("X-Webhook-Secret".to_owned(), hmac_secret.to_owned()),
                    ("X-Event-Type".to_owned(), "ban_created".to_owned()),
                ],
                ttl_secs: None,
            },
            t0,
        )
        .unwrap();

    let leaky_transport = ScriptedTransport::new(vec![TransportOutcome::TransientError(format!(
        "curl error hitting https://discord.com/api/webhooks/123456789/{discord_secret}?token={query_secret} with Authorization: Bearer {bearer_secret}"
    ))]);
    assert_eq!(q.process_due(&leaky_transport, t0, 4).unwrap(), 1);

    let list_json = q.list_deliveries_json(None, 20).unwrap();
    let detail_json = q.delivery_detail_json(&id).unwrap();

    for payload in [&list_json, &detail_json] {
        for secret in [discord_secret, query_secret, bearer_secret, hmac_secret] {
            assert!(
                !payload.contains(secret),
                "secret '{secret}' leaked into payload: {payload}"
            );
        }
        assert!(payload.contains("[REDACTED]"));
    }
    assert!(detail_json.contains("ban_created"));
    assert!(detail_json.contains("wait=true"));
}

/// An upstream outage that lasts until the test says so: every delivery attempt blocks in
/// `deliver` until it is granted a permit (or `OUTAGE_SAFETY_CAP` passes, so a failing test
/// ends instead of hanging), then fails like a dead endpoint. Nothing here depends on how fast
/// the machine is: the test decides exactly when each attempt ends.
struct GatedOutageTransport {
    permits: Mutex<usize>,
    changed: Condvar,
    entered: AtomicUsize,
}

const OUTAGE_SAFETY_CAP: Duration = Duration::from_secs(10);

impl GatedOutageTransport {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            permits: Mutex::new(0),
            changed: Condvar::new(),
            entered: AtomicUsize::new(0),
        })
    }

    /// Lets `n` more blocked (or future) attempts fail.
    fn grant(&self, n: usize) {
        *self.permits.lock().unwrap() += n;
        self.changed.notify_all();
    }

    /// Delivery attempts that have started so far.
    fn entered(&self) -> usize {
        self.entered.load(Ordering::SeqCst)
    }
}

impl WebhookTransport for GatedOutageTransport {
    fn deliver(&self, _req: &OutboundWebhookRequest) -> TransportOutcome {
        self.entered.fetch_add(1, Ordering::SeqCst);
        let guard = self.permits.lock().unwrap();
        let (mut guard, _) = self
            .changed
            .wait_timeout_while(guard, OUTAGE_SAFETY_CAP, |permits| *permits == 0)
            .unwrap();
        *guard = guard.saturating_sub(1);
        TransportOutcome::TransientError("upstream outage".to_owned())
    }
}

#[test]
fn f19_failure_isolation_outage_never_stalls_gameplay_tick_thread() {
    let dir = unique_temp_dir("f19_isolation");
    let db_path = dir.join("isolated_webhooks.sqlite");
    let outage = GatedOutageTransport::new();
    let svc = ReliableWebhookService::start_with_transport(
        Some(&db_path),
        test_webhook_policy(),
        outage.clone(),
    )
    .unwrap();
    let handle = svc.handle();

    // Enqueue 5 webhooks from the simulated gameplay tick thread while the remote endpoint is
    // down: every delivery attempt stays stuck until this test lets it fail, so a tick thread
    // that waited for a delivery (or for the worker) would wait out `OUTAGE_SAFETY_CAP`.
    let start = Instant::now();
    for i in 0..5 {
        let res = handle.perform_request(
            "americasm-chat",
            "https://hooks.example.com/slow",
            "POST",
            &format!(r#"{{"msg":{i}}}"#),
            &[],
        );
        assert_eq!(res.as_deref(), Ok("queued"));
    }
    let elapsed = start.elapsed();
    // Queueing five webhooks is microseconds of work; the regression blocks for the whole
    // outage (10 s here). 5 s sits far from both, so only the blocking behaviour trips it.
    assert!(
        elapsed < OUTAGE_SAFETY_CAP / 2,
        "tick-thread enqueue took {elapsed:?} — webhook outage MUST NOT stall gameplay ticks!"
    );
    assert_eq!(handle.accepted_count(), 5);

    // End the outage and verify admin inspection works: the five commands were sent before
    // this query and the worker handles its channel in order, so all of them are persisted.
    outage.grant(usize::MAX / 2);
    let snapshot = handle.list_deliveries_json(None, 20).unwrap();
    assert!(snapshot.contains("americasm-chat"));

    drop(svc);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn f19_configured_destination_blocks_path_traversal_segment_boundary_and_wildcard_host_bypass() {
    let policy = WebhookQueuePolicy {
        allowed_hosts: vec!["*.example.com".to_owned()],
        configured_destinations: vec![
            "https://hooks.example.com/allowed/".to_owned(),
            "https://hooks.example.com/v1".to_owned(),
            "https://exact.example.com".to_owned(),
        ],
        ..test_webhook_policy()
    };
    let t0 = 1_700_005_000u64;
    let mut q = PersistentWebhookQueue::open_in_memory(policy, t0).unwrap();

    for bypass_url in [
        "https://hooks.example.com/allowed/../secret",
        "https://hooks.example.com/allowed/%2e%2e/secret",
        "https://hooks.example.com/allowed/%2E%2E/secret",
        "https://hooks.example.com/allowed/./secret",
        "https://hooks.example.com/v1-evil",
        "https://hooks.example.com/v1_evil/events",
        "https://exact.example.com.evil.example.com/x",
        "http://exact.example.com/x",
    ] {
        let err = q
            .enqueue(
                EnqueueWebhookRequest {
                    resource: "res".to_owned(),
                    url: bypass_url.to_owned(),
                    method: "POST".to_owned(),
                    body: "{}".to_owned(),
                    headers: vec![],
                    ttl_secs: None,
                },
                t0,
            )
            .unwrap_err();
        assert!(
            matches!(err, WebhookQueueError::PolicyRejected(_)),
            "expected PolicyRejected for bypass URL '{bypass_url}', got {err:?}"
        );
    }

    for valid_url in [
        "https://hooks.example.com/allowed/events",
        "https://hooks.example.com/v1",
        "https://hooks.example.com/v1/events?ok=1",
        "https://exact.example.com/any/path",
    ] {
        q.enqueue(
            EnqueueWebhookRequest {
                resource: "res".to_owned(),
                url: valid_url.to_owned(),
                method: "POST".to_owned(),
                body: "{}".to_owned(),
                headers: vec![],
                ttl_secs: None,
            },
            t0,
        )
        .unwrap_or_else(|e| panic!("expected valid configured destination '{valid_url}', got {e}"));
    }
}

#[test]
fn f19_redact_diagnostic_text_scrubs_key_prefixed_and_embedded_urls() {
    use americasm_server::redact_diagnostic_text;

    let sample = r#"POST failed url=https://discord.com/api/webhooks/123456789/SECRET_DISCORD_TOK target="https://hooks.example.com/ev?api_key=SECRET_API_KEY&ok=1" endpoint=(http://hooks.example.com/hook?token=SECRET_QTOK)"#;
    let redacted = redact_diagnostic_text(sample);
    for secret in ["SECRET_DISCORD_TOK", "SECRET_API_KEY", "SECRET_QTOK"] {
        assert!(
            !redacted.contains(secret),
            "secret '{secret}' leaked in redacted diagnostic: {redacted}"
        );
    }
    assert!(redacted.contains("url=https://discord.com/api/webhooks/123456789/[REDACTED]"));
    assert!(redacted.contains("api_key=[REDACTED]"));
    assert!(redacted.contains("ok=1"));
}

#[test]
fn f19_redact_diagnostic_text_survives_multibyte_text_after_the_scheme() {
    use americasm_server::redact_diagnostic_text;

    // The character after `http://` straddles the 8-byte offset probed for `https://`.
    let redacted =
        redact_diagnostic_text("connect failed: http://\u{00e9}xample.test/hook?token=SECRET_QTOK");
    assert!(!redacted.contains("SECRET_QTOK"), "{redacted}");
    assert!(redacted.contains("http://"), "{redacted}");
}

#[test]
fn f16_snapshots_pruned_alongside_bounded_history() {
    use americasm_server::MAX_HISTORY_PER_RESOURCE;

    let dir = unique_temp_dir("f16_prune_snapshots");
    let db_path = dir.join("config_prune.sqlite");
    let schema = parse_config_schema_toml("americasm-economy", ECONOMY_SCHEMA_TOML).unwrap();
    let owner = ConfigActor::new("owner", ConfigAdminRole::Superadmin);

    let total_revisions = MAX_HISTORY_PER_RESOURCE + 5;
    {
        let mut store = ResourceConfigStore::open(&db_path).unwrap();
        store.register_schema(schema).unwrap();
        for rev in 1..=total_revisions {
            let mut patch = BTreeMap::new();
            patch.insert(
                "ledger_api_key".to_owned(),
                ConfigValue::Text(format!("rotated-secret-key-{rev:04}")),
            );
            store
                .apply_patch("americasm-economy", &owner, &patch, "Rotate")
                .unwrap();
        }
        // Revision 1..=5 must have been pruned from snapshots while rev 0 and latest 500 remain.
        assert!(matches!(
            store.rollback_to_revision_with_hook("americasm-economy", &owner, 1, "Old", |_, _| Ok(())),
            Err(ConfigStoreError::RevisionNotFound { revision: 1, .. })
        ));
        assert!(
            store
                .rollback_to_revision_with_hook("americasm-economy", &owner, 0, "Baseline", |_, _| Ok(()))
                .is_ok()
        );
    }

    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let distinct_snaps: i64 = conn
        .query_row(
            "SELECT COUNT(DISTINCT revision) FROM resource_config_snapshots WHERE resource = 'americasm-economy'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        distinct_snaps <= (MAX_HISTORY_PER_RESOURCE as i64) + 1,
        "snapshot table grew past cap: {distinct_snaps} distinct revisions"
    );
    let leaked_old_secret: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM resource_config_snapshots WHERE value_json LIKE '%rotated-secret-key-0001%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(leaked_old_secret, 0, "pruned revision secret must be removed from SQLite");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn f19_admin_queries_never_starve_during_multi_delivery_outage() {
    let dir = unique_temp_dir("f19_no_starve");
    let db_path = dir.join("no_starve.sqlite");
    let outage = GatedOutageTransport::new();
    let svc = ReliableWebhookService::start_with_transport(
        Some(&db_path),
        test_webhook_policy(),
        outage.clone(),
    )
    .unwrap();
    let handle = svc.handle();

    // Queue 5 deliveries to a dead endpoint: the worker has five attempts to make.
    for i in 0..5 {
        assert_eq!(
            handle
                .perform_request(
                    "americasm-chat",
                    "https://hooks.example.com/outage",
                    "POST",
                    &format!(r#"{{"i":{i}}}"#),
                    &[],
                )
                .as_deref(),
            Ok("queued")
        );
    }

    // The worker is inside its first attempt, the other four deliveries queued behind it. Let
    // that attempt fail: the worker then takes the four commands waiting for it and starts the
    // second attempt, with a backlog of due deliveries still ahead of it.
    let wait_started = Instant::now();
    while outage.entered() == 0 {
        assert!(
            wait_started.elapsed() < OUTAGE_SAFETY_CAP,
            "the worker never started a delivery attempt"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    outage.grant(1);
    while outage.entered() < 2 {
        assert!(
            wait_started.elapsed() < OUTAGE_SAFETY_CAP,
            "the worker never started its second delivery attempt"
        );
        std::thread::sleep(Duration::from_millis(2));
    }

    // An admin query issued now, mid-outage, must be served between single attempts, not after
    // the whole backlog. Let the attempts fail one at a time and watch when the answer comes: a
    // worker that serves its channel between attempts answers after the second one, a starving
    // worker only after it has been through the whole backlog of five.
    let query_handle = handle.clone();
    let (list_tx, list_rx) = std::sync::mpsc::channel();
    let query = std::thread::spawn(move || {
        let _ = list_tx.send(query_handle.list_deliveries_json(None, 20));
    });
    let started = Instant::now();
    let mut list = None;
    while list.is_none() {
        assert!(
            started.elapsed() < 2 * OUTAGE_SAFETY_CAP,
            "admin list must not starve during outage (attempts started: {})",
            outage.entered()
        );
        let attempts_before = outage.entered();
        outage.grant(1);
        // Wait for this attempt to end: either the answer arrives, or the worker starts the
        // next attempt (and blocks in it).
        while list.is_none() && outage.entered() == attempts_before {
            list = list_rx.try_recv().ok();
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    let list = list
        .unwrap()
        .expect("admin list must succeed during outage");
    assert!(list.contains("stats"));
    assert!(
        outage.entered() <= 3,
        "the query was served only after {} of the 5 queued attempts",
        outage.entered()
    );

    outage.grant(usize::MAX / 2);
    query.join().expect("query thread");
    drop(svc);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn f16_and_f19_admin_http_end_to_end_resource_config_and_durable_webhook_dispatcher() {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use americasm_server::webhook::WebhookDispatcher;
    use americasm_server::{AdminApiRequest, AdminHttpServer};

    let dir = unique_temp_dir("f16_f19_http_e2e");
    let cfg_db = dir.join("resource_configs.sqlite");
    let wh_db = dir.join("webhooks.sqlite");

    // 1. Setup F16 ResourceConfigStore + real live-apply callback (which can fail on demand).
    let schema = parse_config_schema_toml("americasm-economy", ECONOMY_SCHEMA_TOML).unwrap();
    let mut cfg_store = ResourceConfigStore::open(&cfg_db).unwrap();
    cfg_store.register_schema(schema).unwrap();
    let cfg_store = Arc::new(Mutex::new(cfg_store));

    let fail_apply = Arc::new(AtomicBool::new(false));
    let fail_apply_cb = Arc::clone(&fail_apply);
    let applied_calls = Arc::new(AtomicUsize::new(0));
    let applied_calls_cb = Arc::clone(&applied_calls);

    // 2. Setup F19 WebhookDispatcher (wired directly into webhook.rs!) with flaky transport (503 -> 429 -> 204).
    struct FlakySequenceTransport {
        attempts: Mutex<Vec<(String, u32)>>,
    }
    impl WebhookTransport for FlakySequenceTransport {
        fn deliver(&self, req: &OutboundWebhookRequest) -> TransportOutcome {
            let mut log = self.attempts.lock().unwrap();
            log.push((req.delivery_id.clone(), req.attempt_no));
            match log.len() {
                1 => TransportOutcome::HttpStatus(503),
                2 => TransportOutcome::HttpStatus(429),
                _ => TransportOutcome::HttpStatus(204),
            }
        }
    }
    let transport = Arc::new(FlakySequenceTransport {
        attempts: Mutex::new(Vec::new()),
    });
    let policy = WebhookQueuePolicy {
        allowed_hosts: vec!["discord.com".to_owned()],
        initial_backoff_secs: 1,
        max_backoff_secs: 2,
        max_attempts: 4,
        ..WebhookQueuePolicy::default()
    };
    let dispatcher =
        WebhookDispatcher::with_transport(Some(&wh_db), policy, transport.clone()).unwrap();
    let wh_handle = dispatcher.handle();

    let mut http = AdminHttpServer::bind("127.0.0.1:0", "f16-f19-token").unwrap();
    http.configure_resource_configs(
        Arc::clone(&cfg_store),
        Some(Arc::new(move |_res, _vals| {
            applied_calls_cb.fetch_add(1, Ordering::SeqCst);
            if fail_apply_cb.load(Ordering::SeqCst) {
                Err("simulated live resource reload error".to_owned())
            } else {
                Ok(())
            }
        })),
    );
    http.attach_webhook_handle(wh_handle.clone());

    let host = http.local_addr().to_string();
    let mut dispatch = |method: &str, path: &str, body: &str| -> (u16, String) {
        let raw = format!(
            "{method} {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer f16-f19-token\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let resp = http.dispatch_in_process(
            raw.as_bytes(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Instant::now(),
            &mut |req| match req {
                AdminApiRequest::RestartResource { resource } => {
                    (200, format!(r#"{{"ok":true,"resource":"{resource}"}}"#))
                }
                _ => (500, r#"{"error":"unexpected fallback"}"#.to_owned()),
            },
        );
        let text = String::from_utf8(resp).unwrap();
        let (head, b) = text.split_once("\r\n\r\n").unwrap();
        let status = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u16>()
            .unwrap();
        (status, b.to_owned())
    };

    // F16-A: Atomic multi-field rejection (1 valid + 1 out-of-range) leaves state untouched.
    let bad_apply = r#"{"resource":"americasm-economy","actor":"owner","actor_role":"superadmin","reason":"bad batch","values":{"starting_cash":999999999,"tax_rate":0.1}}"#;
    let (st, body) = dispatch("POST", "/v1/ops/resource-config/apply", bad_apply);
    assert_eq!(st, 400, "invalid multi-field batch must fail: {body}");
    assert_eq!(applied_calls.load(Ordering::SeqCst), 0);

    // F16-B: Live apply hook failure returns 422 and rolls back cleanly!
    fail_apply.store(true, Ordering::SeqCst);
    let good_live = r#"{"resource":"americasm-economy","actor":"owner","actor_role":"superadmin","reason":"hook fail","values":{"starting_cash":750}}"#;
    let (st, body) = dispatch("POST", "/v1/ops/resource-config/apply", good_live);
    assert_eq!(st, 422, "hook failure must return 422: {body}");
    assert_eq!(
        cfg_store.lock().unwrap().revision("americasm-economy").unwrap(),
        0
    );

    // F16-C: Restart-only field persists to SQLite, flags restart_required, and /v1/resource/restart clears it!
    fail_apply.store(false, Ordering::SeqCst);
    let restart_apply = r#"{"resource":"americasm-economy","actor":"owner","actor_role":"superadmin","reason":"change districts","values":{"active_districts":["downtown","harbor","airport"]}}"#;
    let (st, body) = dispatch("POST", "/v1/ops/resource-config/apply", restart_apply);
    assert_eq!(st, 200, "restart-only apply failed: {body}");
    assert!(body.contains(r#""restart_required":true"#));

    let (st, _) = dispatch(
        "POST",
        "/v1/resource/restart",
        r#"{"resource":"americasm-economy"}"#,
    );
    assert_eq!(st, 200);
    assert!(
        cfg_store
            .lock()
            .unwrap()
            .pending_restart_keys("americasm-economy")
            .unwrap()
            .is_empty()
    );

    // F19: Enqueue through REAL WebhookDispatcher::handle() (HttpBridge::perform_request) ->
    // durable retry with stable whd_* delivery ID & redacted diagnostics on /v1/ops/webhooks!
    let secret_url = "https://discord.com/api/webhooks/998877665544/TOP_SECRET_WEBHOOK_TOKEN_ABCDE?api_key=RAWKEY999";
    let enqueue_res = wh_handle.perform_request(
        "americasm-economy",
        secret_url,
        "POST",
        r#"{"content":"audit alert"}"#,
        &[("Authorization".to_owned(), "Bearer SUPER_SECRET_BEARER".to_owned())],
    );
    assert_eq!(enqueue_res.as_deref(), Ok("queued"));
    assert_eq!(wh_handle.enqueued_count(), 1);

    // Wait briefly for durable retry loop (backoff 1s + 2s -> delivered on attempt 3).
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if transport.attempts.lock().unwrap().len() >= 3 || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let attempts = transport.attempts.lock().unwrap().clone();
    assert!(
        attempts.len() >= 3,
        "expected 3 durable retry attempts via WebhookDispatcher, got {attempts:?}"
    );
    // Stable delivery ID across all retries!
    assert_eq!(attempts[0].0, attempts[1].0);
    assert_eq!(attempts[1].0, attempts[2].0);
    assert!(attempts[0].0.starts_with("whd_"));
    assert_eq!((attempts[0].1, attempts[1].1, attempts[2].1), (1, 2, 3));

    // Inspect via live HTTP /v1/ops/webhooks & /v1/ops/webhooks/detail -> ZERO secret leakage!
    let (st, list_body) = dispatch("GET", "/v1/ops/webhooks?limit=20", "");
    assert_eq!(st, 200, "GET /v1/ops/webhooks failed: {list_body}");
    assert!(list_body.contains(&attempts[0].0));
    assert!(list_body.contains(r#""status":"delivered""#));
    assert!(!list_body.contains("TOP_SECRET_WEBHOOK_TOKEN_ABCDE"));
    assert!(!list_body.contains("RAWKEY999"));
    assert!(!list_body.contains("SUPER_SECRET_BEARER"));

    let (st, detail_body) = dispatch(
        "GET",
        &format!("/v1/ops/webhooks/detail?id={}", attempts[0].0),
        "",
    );
    assert_eq!(st, 200, "GET /v1/ops/webhooks/detail failed: {detail_body}");
    assert!(!detail_body.contains("TOP_SECRET_WEBHOOK_TOKEN_ABCDE"));
    assert!(!detail_body.contains("SUPER_SECRET_BEARER"));
    assert!(detail_body.contains("[REDACTED]"));

    drop(dispatcher);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn f16_and_f19_in_memory_sqlite_path_guard_never_creates_literal_memory_files() {
    use std::path::Path;

    use americasm_server::webhook::WebhookDispatcher;
    use americasm_server::{derive_sibling_sqlite_path, is_in_memory_sqlite_path};

    assert!(is_in_memory_sqlite_path(Path::new(":memory:")));
    assert!(is_in_memory_sqlite_path(Path::new("file::memory:?cache=shared")));
    assert!(is_in_memory_sqlite_path(Path::new("")));
    assert!(!is_in_memory_sqlite_path(Path::new("server.db")));
    assert!(derive_sibling_sqlite_path(Path::new(":memory:"), "webhooks.sqlite").is_none());
    assert_eq!(
        derive_sibling_sqlite_path(Path::new("data/server.db"), "webhooks.sqlite"),
        Some(PathBuf::from("data/server.webhooks.sqlite"))
    );

    let cfg = ResourceConfigStore::open(Path::new(":memory:")).unwrap();
    assert!(cfg.registered_resources().is_empty());
    let wh = WebhookDispatcher::with_sqlite(Path::new(":memory:"), WebhookQueuePolicy::default())
        .unwrap();
    assert_eq!(wh.handle().enqueued_count(), 0);
    assert!(!Path::new(":memory:").exists());
    assert!(!Path::new(":memory:.webhooks.sqlite").exists());
}
