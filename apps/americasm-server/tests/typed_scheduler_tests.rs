//! End-to-end integration tests for F12 (Optional Typed Network Events) and F13
//! (Restart-Safe Scheduled Tasks).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use americasm_proto::{EventTarget, PlayerId};
use americasm_resources::{EventDirection, ResourceCatalog, parse_resource_toml};
use americasm_script_js::{JsSandboxConfig, JsScriptRuntime};
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_scripting::{
    DELIVERY_SEMANTICS, InMemoryHostApi, JobKey, JobState, MAX_DUE_DISPATCHES_PER_TICK,
    MAX_JOB_PAYLOAD_BYTES, MAX_JOBS_PER_RESOURCE, MissedExecutionPolicy, OrphanCleanupPolicy,
    OutboundEvent, RetryPolicy, ScheduleJobRequest, ScriptError, ScriptEvent, ScriptRuntime,
    ScriptSide, ScriptValue, TaskSchedule, TypedEventRegistry, UpsertMode, ValidationErrorCode,
    encode_script_args, encode_typed_event_envelope, generate_js_bindings, generate_lua_bindings,
    generate_typescript_bindings,
};
use americasm_server::{PersistentTaskService, ResourceManager, SharedPersistentTaskService};

mod common;

fn unique_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "americasm_typed_sched_{tag}_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("mkdir dst");
    for entry in fs::read_dir(src).expect("readdir src") {
        let entry = entry.expect("entry");
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if path.is_dir() {
            copy_dir_recursive(&path, &target);
        } else {
            fs::copy(&path, &target).expect("copy file");
        }
    }
}

fn example_typed_events_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("examples")
        .join("example-typed-events")
}

#[test]
fn f12_example_typed_events_resource_bindings_match_generator_and_run_end_to_end() {
    let example_src = example_typed_events_dir();
    let manifest_text =
        fs::read_to_string(example_src.join("resource.toml")).expect("read example resource.toml");
    let manifest = parse_resource_toml(&manifest_text).expect("parse example manifest");
    assert_eq!(manifest.resource.name, "example-typed-events");
    assert_eq!(manifest.events.events.len(), 2);

    // Verify shipped Lua & TypeScript generated bindings match the deterministic generators byte-for-byte.
    let expected_lua = generate_lua_bindings(&manifest.resource.name, &manifest.events);
    let shipped_lua = fs::read_to_string(example_src.join("shared/events_gen.lua"))
        .expect("read events_gen.lua")
        .replace("\r\n", "\n");
    assert_eq!(
        shipped_lua, expected_lua,
        "shipped events_gen.lua drifted from generate_lua_bindings"
    );

    let expected_ts = generate_typescript_bindings(&manifest.resource.name, &manifest.events);
    let shipped_ts = fs::read_to_string(example_src.join("shared/events_gen.ts"))
        .expect("read events_gen.ts")
        .replace("\r\n", "\n");
    assert_eq!(
        shipped_ts, expected_ts,
        "shipped events_gen.ts drifted from generate_typescript_bindings"
    );

    // Load the real example resource into ResourceManager.
    let root = unique_temp_dir("f12_example");
    copy_dir_recursive(&example_src, &root.join("example-typed-events"));

    let mut mgr = ResourceManager::new(&root, common::roomy_lua());
    let (count, errs) = mgr.refresh();
    assert_eq!(count, 1, "errors: {errs:?}");
    mgr.start("example-typed-events")
        .expect("start example-typed-events");
    let _ = mgr.drain_flush();

    let player = PlayerId(7);

    // 1. Invalid C2S payloads must be rejected BEFORE the Lua handler ever runs!
    let mut bad_meta = BTreeMap::new();
    bad_meta.insert("gift".to_owned(), ScriptValue::Bool(true)); // missing required meta.shop_id
    bad_meta.insert("spoof".to_owned(), ScriptValue::Int(1)); // unknown field meta.spoof
    let mut bad_fields = BTreeMap::new();
    bad_fields.insert("item_id".to_owned(), ScriptValue::Str("medkit".to_owned()));
    bad_fields.insert("quantity".to_owned(), ScriptValue::Int(500)); // > max 50
    bad_fields.insert("payment".to_owned(), ScriptValue::Str("gold".to_owned())); // invalid enum
    bad_fields.insert(
        "tags".to_owned(),
        ScriptValue::Array(vec![
            ScriptValue::Str("a".to_owned()),
            ScriptValue::Str("b".to_owned()),
            ScriptValue::Str("c".to_owned()),
            ScriptValue::Str("d".to_owned()),
            ScriptValue::Str("e".to_owned()), // > max_items 4
        ]),
    );
    bad_fields.insert("meta".to_owned(), ScriptValue::Map(bad_meta));

    let bad_bytes =
        encode_script_args(&[encode_typed_event_envelope(2, bad_fields)]).expect("encode");
    let err = mgr
        .dispatch_client_net_event(player, "shop:purchase", &bad_bytes)
        .expect_err("invalid typed C2S payload must be rejected");
    let err_msg = err.to_string();
    assert!(err_msg.contains("quantity"), "missing quantity path: {err_msg}");
    assert!(err_msg.contains("payment"), "missing payment path: {err_msg}");
    assert!(err_msg.contains("tags"), "missing tags path: {err_msg}");
    assert!(err_msg.contains("meta.shop_id"), "missing meta.shop_id path: {err_msg}");
    assert!(err_msg.contains("meta.spoof"), "missing meta.spoof path: {err_msg}");

    // Confirm Lua handler NEVER ran for the rejected event!
    let stats = mgr
        .call_export("example-typed-events", "getStats", vec![])
        .expect("getStats");
    let ScriptValue::Map(stats_map) = stats else {
        panic!("expected stats map");
    };
    assert_eq!(stats_map.get("invocations"), Some(&ScriptValue::Int(0)));

    // 2. Client attempting to spoof an S2C-only event (`shop:receipt`) is blocked at $direction.
    let mut receipt_fields = BTreeMap::new();
    receipt_fields.insert("ok".to_owned(), ScriptValue::Bool(true));
    receipt_fields.insert("total_cost".to_owned(), ScriptValue::Int(0));
    let spoof_bytes =
        encode_script_args(&[encode_typed_event_envelope(1, receipt_fields)]).expect("encode");
    let dir_err = mgr
        .dispatch_client_net_event(player, "shop:receipt", &spoof_bytes)
        .expect_err("client sending s2c-only event must be rejected");
    assert!(dir_err.to_string().contains("$direction"));

    // 3. Valid typed C2S purchase for a VIP item without ACE permission executes handler, which
    //    enforces server-side authorization and returns a typed S2C rejection receipt!
    let mut vip_fields = BTreeMap::new();
    vip_fields.insert(
        "item_id".to_owned(),
        ScriptValue::Str("armored_vest".to_owned()),
    );
    vip_fields.insert("quantity".to_owned(), ScriptValue::Int(1));
    vip_fields.insert("payment".to_owned(), ScriptValue::Str("bank".to_owned()));
    let vip_bytes =
        encode_script_args(&[encode_typed_event_envelope(2, vip_fields.clone())]).expect("encode");
    mgr.dispatch_client_net_event(player, "shop:purchase", &vip_bytes)
        .expect("valid schema dispatches to handler");
    let flush = mgr.drain_flush();
    assert_eq!(flush.outbound_events.len(), 1);
    match &flush.outbound_events[0] {
        OutboundEvent::Client {
            name, target, args, ..
        } => {
            assert_eq!(name, "shop:receipt");
            assert_eq!(*target, EventTarget::Player(player));
            let ScriptValue::Map(env) = &args[0] else {
                panic!("expected typed envelope");
            };
            let ScriptValue::Map(fields) = env.get("fields").unwrap() else {
                panic!("expected fields");
            };
            assert_eq!(fields.get("ok"), Some(&ScriptValue::Bool(false)));
            assert_eq!(
                fields.get("reason"),
                Some(&ScriptValue::Str("vip permission required".to_owned()))
            );
        }
        other => panic!("expected Client event, got {other:?}"),
    }

    // 4. Register verified identity + grant ACE permission `shop.vip` to player 7 and retry -> succeeds!
    let mut id_map = BTreeMap::new();
    id_map.insert(player, "cta:0000000000000007".to_owned());
    mgr.sync_player_identities(id_map);
    {
        let ace = mgr.ace();
        let mut guard = ace.lock().unwrap();
        guard
            .add_ace("identifier.cta:0000000000000007", "shop.vip", true, None)
            .expect("grant ace");
    }
    mgr.dispatch_client_net_event(player, "shop:purchase", &vip_bytes)
        .expect("authorized VIP purchase succeeds");
    let flush2 = mgr.drain_flush();
    assert_eq!(flush2.outbound_events.len(), 1);
    match &flush2.outbound_events[0] {
        OutboundEvent::Client { name, args, .. } => {
            assert_eq!(name, "shop:receipt");
            let ScriptValue::Map(env) = &args[0] else {
                panic!("expected typed envelope");
            };
            let ScriptValue::Map(fields) = env.get("fields").unwrap() else {
                panic!("expected fields");
            };
            assert_eq!(fields.get("ok"), Some(&ScriptValue::Bool(true)));
            assert_eq!(fields.get("total_cost"), Some(&ScriptValue::Int(900)));
            assert_eq!(
                fields.get("order_id"),
                Some(&ScriptValue::Str("ORD-0001".to_owned()))
            );
        }
        other => panic!("expected Client event, got {other:?}"),
    }

    // 5. v1 backward-compatible unversioned positional call also works (`min_version = 1`).
    let legacy_v1_bytes = encode_script_args(&[
        ScriptValue::Str("medkit".to_owned()),
        ScriptValue::Int(2),
        ScriptValue::Str("cash".to_owned()),
    ])
    .expect("encode");
    mgr.dispatch_client_net_event(player, "shop:purchase", &legacy_v1_bytes)
        .expect("v1 positional call accepted because min_version=1");
    let flush3 = mgr.drain_flush();
    assert_eq!(flush3.outbound_events.len(), 1);

    let metrics = mgr.typed_events().metrics();
    assert_eq!(metrics.validated_c2s, 3);
    assert_eq!(metrics.rejected_c2s, 2);
    assert_eq!(metrics.validated_s2c, 3);
    assert_eq!(metrics.rejected_s2c, 0);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn f12_javascript_runtime_typed_events_and_untyped_coexistence() {
    let root = unique_temp_dir("f12_js_coexist");

    // 1. Typed JS resource.
    let js_dir = root.join("js-typed-shop");
    fs::create_dir_all(&js_dir).unwrap();
    fs::write(
        js_dir.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "js-typed-shop"
version = "1.0.0"
runtime = "js"

[scripts]
server = ["main.js"]

[[events]]
name = "js:order"
direction = "c2s"
version = 2
min_version = 2
require_version_envelope = true
max_payload_bytes = 512
args = [
  { name = "sku", type = "string", required = true, min_len = 2, max_len = 16 },
  { name = "qty", type = "int", required = true, min = 1, max = 10 }
]

[[events]]
name = "js:order_ack"
direction = "s2c"
version = 1
args = [
  { name = "sku", type = "string", required = true },
  { name = "accepted", type = "bool", required = true }
]
"#,
    )
    .unwrap();
    fs::write(
        js_dir.join("main.js"),
        r#"
let count = 0;
let lastSku = "";
let lastQty = 0;

RegisterTypedNetEvent("js:order", function(payload, src) {
    count = count + 1;
    lastSku = payload.sku;
    lastQty = payload.qty;
    TriggerTypedClientEvent("js:order_ack", src, { sku: payload.sku, accepted: true });
});

exports("stats", function() {
    return { count: count, sku: lastSku, qty: lastQty };
});
"#,
    )
    .unwrap();

    // 2. Legacy untyped Lua resource running side-by-side.
    let lua_dir = root.join("legacy-untyped");
    fs::create_dir_all(&lua_dir).unwrap();
    fs::write(
        lua_dir.join("resource.toml"),
        r#"
[resource]
api_version = 1
name = "legacy-untyped"
version = "1.0.0"

[scripts]
server = ["main.lua"]
"#,
    )
    .unwrap();
    fs::write(
        lua_dir.join("main.lua"),
        r#"
local seen = {}
RegisterNetEvent("legacy:ping", function(a, b)
    seen = { a, b }
    TriggerClientEvent("legacy:pong", source, a, b)
end)
exports("last", function() return seen end)
"#,
    )
    .unwrap();

    let mut mgr = ResourceManager::new(&root, common::roomy_lua());
    let (count, errs) = mgr.refresh();
    assert_eq!(count, 2, "errs: {errs:?}");
    mgr.start("js-typed-shop").expect("start js typed");
    mgr.start("legacy-untyped").expect("start legacy untyped");
    let _ = mgr.drain_flush();

    let player = PlayerId(3);

    // Wrong version (v1 when min_version=2) rejected before JS handler runs.
    let mut order_fields = BTreeMap::new();
    order_fields.insert("sku".to_owned(), ScriptValue::Str("WRENCH".to_owned()));
    order_fields.insert("qty".to_owned(), ScriptValue::Int(2));
    let v1_bytes =
        encode_script_args(&[encode_typed_event_envelope(1, order_fields.clone())]).unwrap();
    let v_err = mgr
        .dispatch_client_net_event(player, "js:order", &v1_bytes)
        .expect_err("v1 must fail when min_version=2");
    assert!(v_err.to_string().contains("$version"));

    // Payload exceeding max_payload_bytes (512) rejected before JS handler runs.
    let mut big_fields = BTreeMap::new();
    big_fields.insert("sku".to_owned(), ScriptValue::Str("X".repeat(600)));
    big_fields.insert("qty".to_owned(), ScriptValue::Int(1));
    let big_bytes = encode_script_args(&[encode_typed_event_envelope(2, big_fields)]).unwrap();
    let size_err = mgr
        .dispatch_client_net_event(player, "js:order", &big_bytes)
        .expect_err("oversized payload must fail");
    assert!(size_err.to_string().contains("$payload"));

    // Verify JS handler count is still 0!
    let st0 = mgr.call_export("js-typed-shop", "stats", vec![]).unwrap();
    if let ScriptValue::Map(m) = st0 {
        assert_eq!(m.get("count"), Some(&ScriptValue::Int(0)));
    } else {
        panic!("expected stats map");
    }

    // Valid v2 envelope dispatches to JS `RegisterTypedNetEvent` and emits typed S2C `js:order_ack`.
    let v2_bytes = encode_script_args(&[encode_typed_event_envelope(2, order_fields)]).unwrap();
    mgr.dispatch_client_net_event(player, "js:order", &v2_bytes)
        .expect("valid v2 js:order");
    let flush = mgr.drain_flush();
    assert_eq!(flush.outbound_events.len(), 1);
    assert!(matches!(
        &flush.outbound_events[0],
        OutboundEvent::Client { name, target, .. } if name == "js:order_ack" && *target == EventTarget::Player(player)
    ));
    let st1 = mgr.call_export("js-typed-shop", "stats", vec![]).unwrap();
    if let ScriptValue::Map(m) = st1 {
        assert_eq!(m.get("count"), Some(&ScriptValue::Int(1)));
        assert_eq!(m.get("sku"), Some(&ScriptValue::Str("WRENCH".to_owned())));
        assert_eq!(m.get("qty"), Some(&ScriptValue::Int(2)));
    } else {
        panic!("expected stats map");
    }

    // Untyped legacy Lua resource continues working identically!
    let legacy_bytes =
        encode_script_args(&[ScriptValue::Str("hello".to_owned()), ScriptValue::Int(99)]).unwrap();
    mgr.dispatch_client_net_event(player, "legacy:ping", &legacy_bytes)
        .expect("untyped event works");
    let flush2 = mgr.drain_flush();
    assert_eq!(flush2.outbound_events.len(), 1);
    assert!(matches!(
        &flush2.outbound_events[0],
        OutboundEvent::Client { name, .. } if name == "legacy:pong"
    ));

    // Also test standalone JsScriptRuntime client-side TriggerTypedServerEvent validation + generated JS helpers.
    let mut catalog = ResourceCatalog::new(&root);
    let _ = catalog.refresh();
    let bundle = catalog.start_with_deps("js-typed-shop").unwrap().pop().unwrap();
    let js_helpers = generate_js_bindings("js-typed-shop", &bundle.manifest.events);
    assert!(js_helpers.contains("sendServerJsOrder"));
    assert!(js_helpers.contains("sendClientJsOrderAck"));

    let host = InMemoryHostApi::new();
    let mut client_js = JsScriptRuntime::new(ScriptSide::Client, JsSandboxConfig::default());
    let client_root = unique_temp_dir("f12_js_client");
    let cres = client_root.join("js-client");
    fs::create_dir_all(&cres).unwrap();
    fs::write(
        cres.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "js-client"
version = "1.0.0"
runtime = "js"

[scripts]
client = ["client.js"]

[[events]]
name = "client:move"
direction = "c2s"
version = 1
args = [
  { name = "pos", type = "vec3", required = true }
]
"#,
    )
    .unwrap();
    fs::write(
        cres.join("client.js"),
        r#"
exports("sendValid", function() {
    TriggerTypedServerEvent("client:move", { pos: [10.5, 20.0, 30.25] });
});
exports("sendInvalid", function() {
    TriggerTypedServerEvent("client:move", { pos: [1.0, 2.0] });
});
"#,
    )
    .unwrap();
    let mut ccat = ResourceCatalog::new(&client_root);
    let _ = ccat.refresh();
    let cbundle = ccat.start_with_deps("js-client").unwrap().pop().unwrap();
    client_js.load_resource(&cbundle, &host).expect("load client js");
    client_js
        .call_export("js-client", "sendValid", vec![], &host)
        .expect("valid vec3 send");
    let invalid_err = client_js
        .call_export("js-client", "sendInvalid", vec![], &host)
        .expect_err("2-element vec3 must fail client-side before sending");
    assert!(invalid_err.to_string().contains("pos"));

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&client_root);
}

#[test]
fn f12_malformed_outbound_s2c_dropped_and_duplicate_owner_rejected() {
    let root = unique_temp_dir("f12_s2c_and_conflict");

    // Resource A emits a malformed typed S2C event (negative amount violates min=0).
    let res_a = root.join("res-a");
    fs::create_dir_all(&res_a).unwrap();
    fs::write(
        res_a.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "res-a"
version = "1.0.0"

[scripts]
server = ["main.lua"]

[[events]]
name = "bank:balance"
direction = "s2c"
version = 1
args = [
  { name = "amount", type = "int", required = true, min = 0 }
]
"#,
    )
    .unwrap();
    fs::write(
        res_a.join("main.lua"),
        r#"
exports("emitBad", function()
    TriggerClientEvent("bank:balance", -1, { __am_typed_v = 1, fields = { amount = -50 } })
end)
exports("emitGood", function()
    TriggerClientEvent("bank:balance", -1, { __am_typed_v = 1, fields = { amount = 250 } })
end)
"#,
    )
    .unwrap();

    // Resource B attempts to declare the same typed event name `bank:balance`.
    let res_b = root.join("res-b");
    fs::create_dir_all(&res_b).unwrap();
    fs::write(
        res_b.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "res-b"
version = "1.0.0"

[scripts]
server = ["main.lua"]

[[events]]
name = "bank:balance"
direction = "s2c"
version = 1
args = [ { name = "amount", type = "int", required = true } ]
"#,
    )
    .unwrap();
    fs::write(res_b.join("main.lua"), "print('b')\n").unwrap();

    let mut mgr = ResourceManager::new(&root, common::roomy_lua());
    let _ = mgr.refresh();
    mgr.start("res-a").expect("start res-a");
    let _ = mgr.drain_flush();

    // Conflicting owner res-b must be rejected cleanly without corrupting res-a!
    let conflict_err = mgr
        .start("res-b")
        .expect_err("duplicate typed event owner must fail");
    assert!(conflict_err.to_string().contains("bank:balance"));

    // Malformed S2C is dropped during drain_flush and logged with exact field path `amount`.
    mgr.call_export("res-a", "emitBad", vec![]).unwrap();
    let bad_flush = mgr.drain_flush();
    assert!(
        bad_flush.outbound_events.is_empty(),
        "malformed S2C event must not be transmitted"
    );
    assert!(
        bad_flush
            .logs
            .iter()
            .any(|(r, msg)| r == "res-a" && msg.contains("amount")),
        "developer error with field path must be logged: {:?}",
        bad_flush.logs
    );

    // Valid S2C passes through as canonical envelope.
    mgr.call_export("res-a", "emitGood", vec![]).unwrap();
    let good_flush = mgr.drain_flush();
    assert_eq!(good_flush.outbound_events.len(), 1);

    // Stopping res-a unregisters `bank:balance` so res-b can now start cleanly!
    assert!(mgr.stop("res-a").unwrap());
    assert!(mgr.typed_events().get("bank:balance").is_none());
    mgr.start("res-b").expect("res-b starts after res-a stopped");
    assert_eq!(
        mgr.typed_events().get("bank:balance").map(|(r, _)| r),
        Some("res-b")
    );

    // Direct unit check on registry strict mode & require_permission.
    let mut reg = TypedEventRegistry::new();
    let strict_m = parse_resource_toml(
        r#"
[resource]
api_version = 2
name = "strict-res"
version = "1.0.0"

[events]
strict = true
c2s = [
  { name = "admin:kick", version = 1, require_permission = "command.kick", args = [ { name = "target", type = "player_id" } ] }
]
"#,
    )
    .unwrap()
    .events;
    reg.register_resource("strict-res", &strict_m).unwrap();
    let err_strict = reg
        .validate_outbound_s2c("strict-res", "undeclared:ev", &[])
        .expect_err("strict resource cannot emit undeclared s2c");
    assert!(err_strict.has_violation("$event", ValidationErrorCode::InvalidEnvelope));

    let err_perm = reg
        .validate_inbound_c2s("admin:kick", &[ScriptValue::Int(4)], |_| false)
        .expect_err("missing permission must be rejected");
    assert!(matches!(
        err_perm.to_script_error(),
        ScriptError::PermissionDenied(_)
    ));
    let ok_perm = reg
        .validate_inbound_c2s("admin:kick", &[ScriptValue::Int(4)], |p| {
            p == "command.kick"
        })
        .expect("authorized call passes")
        .expect("typed");
    assert_eq!(ok_perm.direction, EventDirection::C2S);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn f12_cross_runtime_lua_declared_typed_event_reaches_js_listeners_cleanly() {
    let root = unique_temp_dir("f12_cross_runtime_lua_to_js");

    // Lua resource declares a typed C2S event (`market:bid`).
    let lua_dir = root.join("lua-market");
    fs::create_dir_all(&lua_dir).unwrap();
    fs::write(
        lua_dir.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "lua-market"
version = "1.0.0"

[scripts]
server = ["main.lua"]

[[events]]
name = "market:bid"
direction = "c2s"
version = 1
args = [
  { name = "lot_id", type = "string", required = true, max_len = 24 },
  { name = "amount", type = "int", required = true, min = 1 }
]
"#,
    )
    .unwrap();
    fs::write(
        lua_dir.join("main.lua"),
        r#"
local lua_hits = 0
RegisterNetEvent("market:bid", function(lot_id, amount)
    lua_hits = lua_hits + amount
end)
exports("luaHits", function() return lua_hits end)
"#,
    )
    .unwrap();

    // JS resource listens to the Lua-declared typed event using BOTH `RegisterNetEvent` and `RegisterTypedNetEvent`!
    let js_dir = root.join("js-auditor");
    fs::create_dir_all(&js_dir).unwrap();
    fs::write(
        js_dir.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "js-auditor"
version = "1.0.0"
runtime = "js"

[scripts]
server = ["main.js"]
"#,
    )
    .unwrap();
    fs::write(
        js_dir.join("main.js"),
        r#"
let posLot = "";
let posAmount = 0;
let typedLot = "";
let typedAmount = 0;
let typedSrc = 0;

RegisterNetEvent("market:bid", function(lot_id, amount) {
    posLot = lot_id;
    posAmount = amount;
});
RegisterTypedNetEvent("market:bid", function(payload, src) {
    typedLot = payload.lot_id;
    typedAmount = payload.amount;
    typedSrc = src;
});
exports("audit", function() {
    return {
        posLot: posLot,
        posAmount: posAmount,
        typedLot: typedLot,
        typedAmount: typedAmount,
        typedSrc: typedSrc,
    };
});
"#,
    )
    .unwrap();

    let mut mgr = ResourceManager::new(&root, common::roomy_lua());
    let (count, errs) = mgr.refresh();
    assert_eq!(count, 2, "errs: {errs:?}");
    mgr.start("lua-market").expect("start lua-market");
    mgr.start("js-auditor").expect("start js-auditor");

    let mut fields = BTreeMap::new();
    fields.insert("lot_id".to_owned(), ScriptValue::Str("LOT-9".to_owned()));
    fields.insert("amount".to_owned(), ScriptValue::Int(450));
    let wire = encode_script_args(&[encode_typed_event_envelope(1, fields)]).unwrap();

    mgr.dispatch_client_net_event(PlayerId(12), "market:bid", &wire)
        .expect("cross-runtime typed dispatch succeeds");

    assert_eq!(
        mgr.call_export("lua-market", "luaHits", vec![]).unwrap(),
        ScriptValue::Int(450)
    );
    let audit = mgr.call_export("js-auditor", "audit", vec![]).unwrap();
    let ScriptValue::Map(m) = audit else {
        panic!("expected audit map");
    };
    assert_eq!(m.get("posLot"), Some(&ScriptValue::Str("LOT-9".to_owned())));
    assert_eq!(m.get("posAmount"), Some(&ScriptValue::Int(450)));
    assert_eq!(m.get("typedLot"), Some(&ScriptValue::Str("LOT-9".to_owned())));
    assert_eq!(m.get("typedAmount"), Some(&ScriptValue::Int(450)));
    assert_eq!(m.get("typedSrc"), Some(&ScriptValue::Int(12)));

    let _ = fs::remove_dir_all(&root);
}

// ===========================================================================
// F13: Restart-Safe Persistent Scheduled Tasks Tests
// ===========================================================================

#[test]
fn f13_lua_and_js_persistent_jobs_survive_restart_with_idempotency_dedup_and_retries() {
    let root = unique_temp_dir("f13_lua_js_restart");
    let db_path = root.join("scheduler.db");

    // Lua resource with idempotency-key deduplication + a flaky handler that fails once before succeeding.
    let lua_res = root.join("econ-jobs");
    fs::create_dir_all(&lua_res).unwrap();
    fs::write(
        lua_res.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "econ-jobs"
version = "1.0.0"

[scripts]
server = ["main.lua"]
"#,
    )
    .unwrap();
    fs::write(
        lua_res.join("main.lua"),
        r#"
local applied_keys = {}
local payout_total = 0
local delivery_count = 0
local flaky_calls = 0
local seen_flaky_keys = {}

exports("runPayday", function(ctx)
    delivery_count = delivery_count + 1
    if applied_keys[ctx.idempotency_key] then
        return "already_applied"
    end
    applied_keys[ctx.idempotency_key] = true
    payout_total = payout_total + (ctx.payload.amount or 0)
    return "paid"
end)

exports("runFlaky", function(ctx)
    flaky_calls = flaky_calls + 1
    seen_flaky_keys[flaky_calls] = ctx.idempotency_key
    if flaky_calls == 1 then
        error("simulated transient failure on attempt 1")
    end
    return "recovered"
end)

exports("inspectState", function()
    return {
        payout_total = payout_total,
        delivery_count = delivery_count,
        flaky_calls = flaky_calls,
        flaky_key_1 = seen_flaky_keys[1],
        flaky_key_2 = seen_flaky_keys[2],
    }
end)
"#,
    )
    .unwrap();

    // JS resource running a recurring job.
    let js_res = root.join("js-cron");
    fs::create_dir_all(&js_res).unwrap();
    fs::write(
        js_res.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "js-cron"
version = "1.0.0"
runtime = "js"

[scripts]
server = ["main.js"]
"#,
    )
    .unwrap();
    fs::write(
        js_res.join("main.js"),
        r#"
let runs = 0;
let lastKey = "";
exports("heartbeat", function(ctx) {
    runs = runs + 1;
    lastKey = ctx.idempotency_key;
    return runs;
});
exports("getRuns", function() {
    return { runs: runs, lastKey: lastKey };
});
"#,
    )
    .unwrap();

    let mut mgr = ResourceManager::new(&root, common::roomy_lua());
    let (count, errs) = mgr.refresh();
    assert_eq!(count, 2, "errs: {errs:?}");
    mgr.start("econ-jobs").unwrap();
    mgr.start("js-cron").unwrap();

    let (mut svc, rep0) = PersistentTaskService::open(&db_path, 1_000).expect("open store");
    assert_eq!(rep0.loaded_jobs, 0);

    // 1. Schedule a payday job and simulate crash mid-flight AFTER Lua applied side effect!
    let mut payday_payload = BTreeMap::new();
    payday_payload.insert("amount".to_owned(), ScriptValue::Int(500));
    let mut payday_req = ScheduleJobRequest::new(
        "econ-jobs",
        "payday.batch1",
        "runPayday",
        TaskSchedule::OneTime {
            run_at_utc_ms: 10_000,
        },
    );
    payday_req.payload = ScriptValue::Map(payday_payload);
    svc.schedule_job(payday_req, 1_000).unwrap();

    // Poll due, execute Lua handler manually (side effect applied!), then CRASH before report_success!
    let running: BTreeSet<String> = ["econ-jobs".to_owned(), "js-cron".to_owned()]
        .into_iter()
        .collect();
    let due = svc.poll_due(10_000, &running, 8);
    assert_eq!(due.len(), 1);
    let crashed_key = due[0].idempotency_key.clone();
    mgr.call_export("econ-jobs", "runPayday", vec![due[0].to_script_value()])
        .expect("handler ran and committed side effect before crash");
    svc.flush().unwrap();
    svc.shutdown().unwrap();

    // Server restarts at t=11_000 -> recovers interrupted in-flight job with SAME idempotency_key!
    let (mut svc2, rep_restart) = PersistentTaskService::open(&db_path, 11_000).expect("reopen");
    assert_eq!(rep_restart.loaded_jobs, 1);
    assert_eq!(rep_restart.in_flight_requeued, 1);

    // Retry fires at 11_000 + 5_000 = 16_000. Handler sees duplicate idempotency_key -> NO double payout!
    let results = svc2.step_with_resource_manager(&mut mgr, 16_000);
    assert_eq!(results.len(), 1);
    assert!(results[0].succeeded);
    assert_eq!(results[0].idempotency_key, crashed_key);

    let st = mgr.call_export("econ-jobs", "inspectState", vec![]).unwrap();
    let ScriptValue::Map(m) = st else {
        panic!("expected state map");
    };
    assert_eq!(m.get("delivery_count"), Some(&ScriptValue::Int(2)));
    assert_eq!(
        m.get("payout_total"),
        Some(&ScriptValue::Int(500)),
        "idempotency_key dedup must prevent double-credit on at-least-once redelivery"
    );

    // 2. Schedule flaky job: attempt 1 errors -> auto-retries with identical idempotency_key -> succeeds!
    let mut flaky_req = ScheduleJobRequest::new(
        "econ-jobs",
        "flaky.sync",
        "runFlaky",
        TaskSchedule::OneTime {
            run_at_utc_ms: 20_000,
        },
    );
    flaky_req.retry_policy = RetryPolicy {
        max_retries: 2,
        base_backoff_ms: 2_000,
        max_backoff_ms: 10_000,
    };
    svc2.schedule_job(flaky_req, 16_500).unwrap();

    let r1 = svc2.step_with_resource_manager(&mut mgr, 20_000);
    assert_eq!(r1.len(), 1);
    assert!(!r1[0].succeeded);
    assert!(svc2.step_with_resource_manager(&mut mgr, 21_999).is_empty());
    let r2 = svc2.step_with_resource_manager(&mut mgr, 22_000);
    assert_eq!(r2.len(), 1);
    assert!(r2[0].succeeded);
    assert_eq!(r1[0].idempotency_key, r2[0].idempotency_key);

    let st2 = mgr.call_export("econ-jobs", "inspectState", vec![]).unwrap();
    let ScriptValue::Map(m2) = st2 else {
        panic!("expected state map");
    };
    assert_eq!(m2.get("flaky_calls"), Some(&ScriptValue::Int(2)));
    assert_eq!(m2.get("flaky_key_1"), m2.get("flaky_key_2"));

    // 3. JS resource recurring job executes and advances schedule.
    let js_req = ScheduleJobRequest::new(
        "js-cron",
        "heartbeat",
        "heartbeat",
        TaskSchedule::Recurring {
            interval_ms: 5_000,
            first_run_utc_ms: 30_000,
            max_executions: Some(2),
        },
    );
    svc2.schedule_job(js_req, 25_000).unwrap();
    let jr1 = svc2.step_with_resource_manager(&mut mgr, 30_000);
    assert_eq!(jr1.len(), 1);
    assert!(jr1[0].succeeded);
    let jr2 = svc2.step_with_resource_manager(&mut mgr, 35_000);
    assert_eq!(jr2.len(), 1);
    assert!(jr2[0].succeeded);
    assert_ne!(jr1[0].idempotency_key, jr2[0].idempotency_key);
    assert_eq!(
        svc2.scheduler()
            .get(&JobKey::new("js-cron", "heartbeat"))
            .unwrap()
            .state,
        JobState::Completed
    );

    // 4. Admin inspection explicitly surfaces honest at-least-once semantics in JSON!
    let snap = svc2.inspect();
    assert_eq!(snap.delivery_semantics, DELIVERY_SEMANTICS);
    let json = snap.to_json().expect("inspection json");
    assert!(json.contains("at-least-once-with-idempotency-key"));
    assert!(json.contains("payday.batch1"));

    svc2.shutdown().unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn f13_missed_policies_cancellation_orphan_cleanup_bounds_and_lightweight_timers_untouched() {
    let root = unique_temp_dir("f13_policies_and_timers");
    let db_path = root.join("tasks.db");

    // 1. Schedule jobs covering RunOnce, Skip, CatchUpBounded, Cancelled, and Orphaned.
    {
        let (mut svc, _) = PersistentTaskService::open(&db_path, 1_000).unwrap();

        let mut r_once = ScheduleJobRequest::new(
            "mod-a",
            "run_once_job",
            "h1",
            TaskSchedule::Recurring {
                interval_ms: 10_000,
                first_run_utc_ms: 10_000,
                max_executions: None,
            },
        );
        r_once.missed_policy = MissedExecutionPolicy::RunOnce;
        svc.schedule_job(r_once, 1_000).unwrap();

        let mut r_skip = ScheduleJobRequest::new(
            "mod-a",
            "skip_job",
            "h2",
            TaskSchedule::Recurring {
                interval_ms: 10_000,
                first_run_utc_ms: 10_000,
                max_executions: None,
            },
        );
        r_skip.missed_policy = MissedExecutionPolicy::Skip;
        svc.schedule_job(r_skip, 1_000).unwrap();

        let mut r_catch = ScheduleJobRequest::new(
            "mod-a",
            "catchup_job",
            "h3",
            TaskSchedule::Recurring {
                interval_ms: 10_000,
                first_run_utc_ms: 10_000,
                max_executions: None,
            },
        );
        r_catch.missed_policy = MissedExecutionPolicy::CatchUpBounded { max_catch_up: 3 };
        svc.schedule_job(r_catch, 1_000).unwrap();

        let r_cancel = ScheduleJobRequest::new(
            "mod-a",
            "cancelled_job",
            "h4",
            TaskSchedule::OneTime {
                run_at_utc_ms: 50_000,
            },
        );
        svc.schedule_job(r_cancel, 1_000).unwrap();
        assert!(
            svc.cancel_job("mod-a", "cancelled_job", "admin cancel", 2_000)
                .unwrap()
        );

        let r_removed = ScheduleJobRequest::new(
            "removed-mod",
            "cleanup_me",
            "h5",
            TaskSchedule::OneTime {
                run_at_utc_ms: 500_000,
            },
        );
        svc.schedule_job(r_removed, 1_000).unwrap();

        // Enforce RejectIfActive upsert mode, payload cap, and minimum recurring interval cap.
        let mut dup = ScheduleJobRequest::new(
            "mod-a",
            "run_once_job",
            "h1",
            TaskSchedule::OneTime {
                run_at_utc_ms: 20_000,
            },
        );
        dup.upsert_mode = UpsertMode::RejectIfActive;
        assert!(svc.schedule_job(dup, 1_000).is_err());

        let mut huge = ScheduleJobRequest::new(
            "mod-a",
            "too_big",
            "h1",
            TaskSchedule::OneTime {
                run_at_utc_ms: 20_000,
            },
        );
        huge.payload = ScriptValue::Str("A".repeat(MAX_JOB_PAYLOAD_BYTES + 128));
        assert!(matches!(
            svc.schedule_job(huge, 1_000),
            Err(ScriptError::PayloadTooLarge { .. })
        ));

        let too_fast = ScheduleJobRequest::new(
            "mod-a",
            "too_fast",
            "h1",
            TaskSchedule::Recurring {
                interval_ms: 50,
                first_run_utc_ms: 20_000,
                max_executions: None,
            },
        );
        assert!(svc.schedule_job(too_fast, 1_000).is_err());

        svc.shutdown().unwrap();
    }

    // 2. Restart after 100s downtime (10 missed 10s intervals!).
    let (mut svc, rep) = PersistentTaskService::open(&db_path, 110_000).unwrap();
    assert_eq!(rep.loaded_jobs, 5);
    assert_eq!(rep.missed_run_once_queued, 1);
    assert_eq!(rep.missed_skipped, 1);
    // 1 slot queued for run_once_job + 3 slots queued for catchup_job = 4 total queued catch-up slots.
    assert_eq!(rep.catch_up_slots_queued, 4);
    assert_eq!(rep.catch_up_overflow_dropped, 8);
    assert_eq!(
        svc.scheduler()
            .get(&JobKey::new("mod-a", "run_once_job"))
            .unwrap()
            .pending_catch_up
            .len(),
        1
    );
    assert_eq!(
        svc.scheduler()
            .get(&JobKey::new("mod-a", "catchup_job"))
            .unwrap()
            .pending_catch_up
            .len(),
        3
    );

    // Cancelled job stays cancelled across restart.
    assert_eq!(
        svc.scheduler()
            .get(&JobKey::new("mod-a", "cancelled_job"))
            .unwrap()
            .state,
        JobState::Cancelled
    );

    // Reconcile installed resources: `removed-mod` is missing -> orphaned, then purged past grace.
    let installed: BTreeSet<String> = ["mod-a".to_owned()].into_iter().collect();
    let policy = OrphanCleanupPolicy::GracePeriodThenPurge { grace_ms: 5_000 };
    let clean1 = svc.reconcile_installed_resources(&installed, policy, 110_000);
    assert_eq!(clean1.newly_orphaned.len(), 1);
    let clean2 = svc.reconcile_installed_resources(&installed, policy, 116_000);
    assert_eq!(clean2.purged.len(), 1);
    assert!(
        svc.scheduler()
            .get(&JobKey::new("removed-mod", "cleanup_me"))
            .is_none()
    );

    // Per-resource cap & per-tick dispatch cap enforcement.
    let cap_res = "cap-mod";
    for idx in 0..MAX_JOBS_PER_RESOURCE {
        svc.schedule_job(
            ScheduleJobRequest::new(
                cap_res,
                format!("job_{idx}"),
                "h",
                TaskSchedule::OneTime {
                    run_at_utc_ms: 200_000,
                },
            ),
            120_000,
        )
        .unwrap();
    }
    assert!(
        svc.schedule_job(
            ScheduleJobRequest::new(
                cap_res,
                "overflow_job",
                "h",
                TaskSchedule::OneTime {
                    run_at_utc_ms: 200_000,
                },
            ),
            120_000,
        )
        .is_err()
    );
    let cap_set: BTreeSet<String> = [cap_res.to_owned()].into_iter().collect();
    let first_tick = svc.poll_due(200_000, &cap_set, 64);
    assert_eq!(
        first_tick.len(),
        MAX_DUE_DISPATCHES_PER_TICK,
        "per-tick dispatch cap must bound burst work"
    );

    // 3. Verify lightweight Lua timers (`SetTimeout` / `CreateThread` / `Wait`) remain 100%
    //    untouched & lightweight with ZERO persistent store writes!
    svc.flush().unwrap();
    let before_ops = svc.store_stats().unwrap().ops_enqueued;

    let timer_res = root.join("lightweight-timers");
    fs::create_dir_all(&timer_res).unwrap();
    fs::write(
        timer_res.join("resource.toml"),
        "[resource]\napi_version = 2\nname = \"lightweight-timers\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"main.lua\"]\n",
    )
    .unwrap();
    fs::write(
        timer_res.join("main.lua"),
        r#"
local timer_fired = 0
local thread_steps = 0
SetTimeout(50, function()
    timer_fired = timer_fired + 1
end)
CreateThread(function()
    thread_steps = thread_steps + 1
    Wait(40)
    thread_steps = thread_steps + 1
end)
exports("timerStats", function()
    return { timer_fired = timer_fired, thread_steps = thread_steps }
end)
"#,
    )
    .unwrap();

    let mut mgr = ResourceManager::new(&root, common::roomy_lua());
    let _ = mgr.refresh();
    mgr.start("lightweight-timers").unwrap();
    for _ in 0..4 {
        mgr.tick(25).unwrap();
    }
    let tstats = mgr
        .call_export("lightweight-timers", "timerStats", vec![])
        .unwrap();
    let ScriptValue::Map(tm) = tstats else {
        panic!("expected timerStats map");
    };
    assert_eq!(tm.get("timer_fired"), Some(&ScriptValue::Int(1)));
    assert_eq!(tm.get("thread_steps"), Some(&ScriptValue::Int(2)));

    let after_ops = svc.store_stats().unwrap().ops_enqueued;
    assert_eq!(
        before_ops, after_ops,
        "lightweight Lua timers must produce ZERO persistent scheduler store writes"
    );

    svc.shutdown().unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn f13_resource_isolation_blocks_cross_resource_handler_and_lifecycle_hook_spoofing() {
    let root = unique_temp_dir("f13_isolation_sec");
    let db_path = root.join("iso.db");

    // Victim resource has a sensitive local `AddEventHandler("victim:payout", ...)` and export.
    let victim = root.join("victim-res");
    fs::create_dir_all(&victim).unwrap();
    fs::write(
        victim.join("resource.toml"),
        "[resource]\napi_version = 2\nname = \"victim-res\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"main.lua\"]\n",
    )
    .unwrap();
    fs::write(
        victim.join("main.lua"),
        r#"
local victim_hits = 0
AddEventHandler("victim:payout", function(_)
    victim_hits = victim_hits + 1
end)
exports("victim:payout", function(_)
    victim_hits = victim_hits + 100
end)
exports("hits", function() return victim_hits end)
"#,
    )
    .unwrap();

    // Evil resource tries to schedule a job targeting `victim:payout` without owning that export.
    let evil = root.join("evil-res");
    fs::create_dir_all(&evil).unwrap();
    fs::write(
        evil.join("resource.toml"),
        "[resource]\napi_version = 2\nname = \"evil-res\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"main.lua\"]\n",
    )
    .unwrap();
    fs::write(evil.join("main.lua"), "print('evil loaded')\n").unwrap();

    let mut mgr = ResourceManager::new(&root, common::roomy_lua());
    let (count, errs) = mgr.refresh();
    assert_eq!(count, 2, "errs: {errs:?}");
    mgr.start("victim-res").unwrap();
    mgr.start("evil-res").unwrap();

    let (mut svc, _) = PersistentTaskService::open(&db_path, 1_000).unwrap();

    // 1. Reserved engine lifecycle hooks are rejected at schedule time!
    for hook in [
        "playerConnecting",
        "onResourceStart",
        "OnEntityCreating",
        "OnWeaponDamage",
        "OnSuspiciousAction",
    ] {
        let bad_req = ScheduleJobRequest::new(
            "evil-res",
            format!("spoof_{hook}"),
            hook,
            TaskSchedule::OneTime {
                run_at_utc_ms: 5_000,
            },
        );
        let err = svc
            .schedule_job(bad_req, 1_000)
            .expect_err("reserved lifecycle hook must be rejected");
        assert!(
            matches!(err, ScriptError::SandboxViolation(_)),
            "expected SandboxViolation for {hook}, got {err:?}"
        );
    }

    // 2. Job owned by `evil-res` targeting `victim:payout` must NEVER invoke `victim-res`!
    let mut cross_req = ScheduleJobRequest::new(
        "evil-res",
        "hijack",
        "victim:payout",
        TaskSchedule::OneTime {
            run_at_utc_ms: 5_000,
        },
    );
    cross_req.retry_policy = RetryPolicy {
        max_retries: 0,
        base_backoff_ms: 1_000,
        max_backoff_ms: 1_000,
    };
    svc.schedule_job(cross_req, 1_000).unwrap();

    let results = svc.step_with_resource_manager(&mut mgr, 5_000);
    assert_eq!(results.len(), 1);
    assert!(
        !results[0].succeeded,
        "evil-res job without local export must fail instead of broadcasting to victim-res"
    );
    assert_eq!(
        mgr.call_export("victim-res", "hits", vec![]).unwrap(),
        ScriptValue::Int(0),
        "victim-res handler must NEVER be invoked by evil-res persistent task"
    );

    svc.shutdown().unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn f13_lua_and_js_end_to_end_schedule_restart_retry_same_op_id_and_ack() {
    let root = unique_temp_dir("f13_lua_js_e2e");
    let db_path = root.join("e2e_tasks.db");

    // 1. Lua resource that schedules, inspects, cancels, simulates unacked interruption, and acks on retry.
    let lua_dir = root.join("lua-sched");
    fs::create_dir_all(&lua_dir).unwrap();
    fs::write(
        lua_dir.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "lua-sched"
version = "1.0.0"

[scripts]
server = ["main.lua"]
"#,
    )
    .unwrap();
    fs::write(
        lua_dir.join("main.lua"),
        r#"
local seen_ops = {}
local last_dispatch_id = 0
local should_ack = false

exports("setupJobs", function()
    local created = SchedulePersistentTask(
        "lua.payout",
        { kind = "one_time", run_at_utc_ms = 50000 },
        "onPayout",
        { player = "alice", amount = 250 },
        {
            missed_policy = "run_once",
            manual_ack = true,
            max_retries = 3,
            base_backoff_ms = 2000,
            max_backoff_ms = 10000,
        }
    )
    SchedulePersistentTask(
        "lua.temp",
        { kind = "one_time", run_at_utc_ms = 90000 },
        "onPayout",
        { temp = true },
        { missed_policy = "skip" }
    )
    local cancelled = CancelPersistentTask("lua.temp", "replaced")
    local fetched = GetPersistentTask("lua.payout")
    local all = ListPersistentTasks()
    return {
        created_state = created.state,
        created_op_id = created.operation_id,
        fetched_state = fetched and fetched.state or "missing",
        cancelled = cancelled,
        list_count = #all,
    }
end)

exports("setAckMode", function(flag)
    should_ack = flag
    return should_ack
end)

exports("onPayout", function(ctx)
    last_dispatch_id = ctx.dispatch_id
    seen_ops[#seen_ops + 1] = {
        op = ctx.operation_id,
        idem = ctx.idempotency_key,
        attempt = ctx.attempt,
        is_retry = ctx.is_retry,
        amount = ctx.payload.amount,
    }
    if should_ack then
        return AckPersistentTask(ctx.dispatch_id, true)
    end
    -- Leave unacked to simulate mid-execution crash/interruption!
    return "unacked"
end)

exports("tryForeignAck", function(foreign_dispatch_id)
    return AckPersistentTask(foreign_dispatch_id, true)
end)

exports("inspectLua", function()
    local status = GetPersistentTask("lua.payout")
    return {
        calls = #seen_ops,
        first_op = seen_ops[1] and seen_ops[1].op or "",
        first_idem = seen_ops[1] and seen_ops[1].idem or "",
        first_attempt = seen_ops[1] and seen_ops[1].attempt or 0,
        first_retry = seen_ops[1] and seen_ops[1].is_retry or false,
        first_amount = seen_ops[1] and seen_ops[1].amount or 0,
        last_dispatch_id = last_dispatch_id,
        state = status and status.state or "missing",
    }
end)
"#,
    )
    .unwrap();

    // 2. JS resource exercising the exact same F13 lifecycle.
    let js_dir = root.join("js-sched");
    fs::create_dir_all(&js_dir).unwrap();
    fs::write(
        js_dir.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "js-sched"
version = "1.0.0"
runtime = "js"

[scripts]
server = ["main.js"]
"#,
    )
    .unwrap();
    fs::write(
        js_dir.join("main.js"),
        r#"
let calls = 0;
let lastOp = "";
let lastIdem = "";
let lastAttempt = 0;
let lastRetry = false;
let lastFee = 0;
let lastDispatchId = 0;
let shouldAck = false;

exports("setupJobs", function() {
    let created = SchedulePersistentTask(
        "js.billing",
        { kind: "one_time", run_at_utc_ms: 55000 },
        "onBilling",
        { guild: "vagos", fee: 900 },
        {
            missed_policy: "run_once",
            manual_ack: true,
            max_retries: 3,
            base_backoff_ms: 2000,
            max_backoff_ms: 10000
        }
    );
    SchedulePersistentTask(
        "js.temp",
        { kind: "one_time", run_at_utc_ms: 95000 },
        "onBilling",
        { temp: true },
        { missed_policy: "skip" }
    );
    let cancelled = CancelPersistentTask("js.temp", "obsolete");
    let fetched = GetPersistentTask("js.billing");
    let all = ListPersistentTasks();
    return {
        created_state: created.state,
        created_op_id: created.operation_id,
        fetched_state: fetched ? fetched.state : "missing",
        cancelled: cancelled,
        list_count: all.length
    };
});

exports("setAckMode", function(flag) {
    shouldAck = flag;
    return shouldAck;
});

exports("onBilling", function(ctx) {
    calls = calls + 1;
    lastOp = ctx.operation_id;
    lastIdem = ctx.idempotency_key;
    lastAttempt = ctx.attempt;
    lastRetry = ctx.is_retry;
    lastFee = ctx.payload.fee;
    lastDispatchId = ctx.dispatch_id;
    if (shouldAck) {
        return AckPersistentTask(ctx.dispatch_id, true);
    }
    return "unacked";
});

exports("inspectJs", function() {
    let status = GetPersistentTask("js.billing");
    return {
        calls: calls,
        last_op: lastOp,
        last_idem: lastIdem,
        last_attempt: lastAttempt,
        last_retry: lastRetry,
        last_fee: lastFee,
        last_dispatch_id: lastDispatchId,
        state: status ? status.state : "missing"
    };
});
"#,
    )
    .unwrap();

    // Boot 1 (now = 10_000): Lua & JS schedule persistent tasks via script bindings, then shut down.
    let (lua_initial_op, js_initial_op) = {
        let (svc, _) = SharedPersistentTaskService::open(&db_path, 10_000).unwrap();
        svc.set_clock_override(Some(10_000));

        let mut mgr = ResourceManager::new(&root, common::roomy_lua());
        mgr.set_persistent_task_bridge(Some(svc.as_bridge()));
        let (count, errs) = mgr.refresh();
        assert_eq!(count, 2, "errs: {errs:?}");
        mgr.start("lua-sched").unwrap();
        mgr.start("js-sched").unwrap();

        let lua_setup = mgr.call_export("lua-sched", "setupJobs", vec![]).unwrap();
        let ScriptValue::Map(lm) = lua_setup else {
            panic!("expected lua setup map");
        };
        assert_eq!(
            lm.get("created_state"),
            Some(&ScriptValue::Str("scheduled".to_owned()))
        );
        assert_eq!(
            lm.get("fetched_state"),
            Some(&ScriptValue::Str("scheduled".to_owned()))
        );
        assert_eq!(lm.get("cancelled"), Some(&ScriptValue::Bool(true)));
        assert_eq!(lm.get("list_count"), Some(&ScriptValue::Int(2)));
        let ScriptValue::Str(lua_op) = lm.get("created_op_id").unwrap().clone() else {
            panic!("expected lua operation_id");
        };

        let js_setup = mgr.call_export("js-sched", "setupJobs", vec![]).unwrap();
        let ScriptValue::Map(jm) = js_setup else {
            panic!("expected js setup map");
        };
        assert_eq!(
            jm.get("created_state"),
            Some(&ScriptValue::Str("scheduled".to_owned()))
        );
        assert_eq!(
            jm.get("fetched_state"),
            Some(&ScriptValue::Str("scheduled".to_owned()))
        );
        assert_eq!(jm.get("cancelled"), Some(&ScriptValue::Bool(true)));
        assert_eq!(jm.get("list_count"), Some(&ScriptValue::Int(2)));
        let ScriptValue::Str(js_op) = jm.get("created_op_id").unwrap().clone() else {
            panic!("expected js operation_id");
        };

        svc.flush().unwrap();
        svc.shutdown().unwrap();
        (lua_op, js_op)
    };

    // Boot 2 (now = 65_000 — PAST both deadlines + 5s misfire grace!): tasks fire, handlers leave
    // them UNACKED, and server crashes/restarts while both remain Running in SQLite WAL.
    let (lua_attempt1_op, js_attempt1_op) = {
        let (svc2, rep2) = SharedPersistentTaskService::open(&db_path, 65_000).unwrap();
        svc2.set_clock_override(Some(65_000));
        assert_eq!(rep2.loaded_jobs, 4);
        assert_eq!(rep2.missed_run_once_queued, 2);

        let mut mgr2 = ResourceManager::new(&root, common::roomy_lua());
        mgr2.set_persistent_task_bridge(Some(svc2.as_bridge()));
        let _ = mgr2.refresh();
        mgr2.start("lua-sched").unwrap();
        mgr2.start("js-sched").unwrap();

        let dispatches = svc2.step_with_resource_manager(&mut mgr2, 65_000);
        assert_eq!(dispatches.len(), 2, "both Lua and JS overdue tasks must fire");

        let lua_st = mgr2.call_export("lua-sched", "inspectLua", vec![]).unwrap();
        let ScriptValue::Map(lm) = lua_st else {
            panic!("expected lua inspect map");
        };
        assert_eq!(lm.get("calls"), Some(&ScriptValue::Int(1)));
        assert_eq!(lm.get("first_attempt"), Some(&ScriptValue::Int(1)));
        assert_eq!(lm.get("first_retry"), Some(&ScriptValue::Bool(false)));
        assert_eq!(lm.get("first_amount"), Some(&ScriptValue::Int(250)));
        assert_eq!(
            lm.get("state"),
            Some(&ScriptValue::Str("running".to_owned())),
            "manual_ack task must remain Running until explicitly acknowledged"
        );
        let ScriptValue::Str(l_op1) = lm.get("first_op").unwrap().clone() else {
            panic!("expected first_op");
        };
        assert_eq!(l_op1, lua_initial_op);
        assert_eq!(lm.get("first_idem"), Some(&ScriptValue::Str(l_op1.clone())));

        let js_st = mgr2.call_export("js-sched", "inspectJs", vec![]).unwrap();
        let ScriptValue::Map(jm) = js_st else {
            panic!("expected js inspect map");
        };
        assert_eq!(jm.get("calls"), Some(&ScriptValue::Int(1)));
        assert_eq!(jm.get("last_attempt"), Some(&ScriptValue::Int(1)));
        assert_eq!(jm.get("last_retry"), Some(&ScriptValue::Bool(false)));
        assert_eq!(jm.get("last_fee"), Some(&ScriptValue::Int(900)));
        assert_eq!(
            jm.get("state"),
            Some(&ScriptValue::Str("running".to_owned()))
        );
        let ScriptValue::Str(j_op1) = jm.get("last_op").unwrap().clone() else {
            panic!("expected last_op");
        };
        assert_eq!(j_op1, js_initial_op);
        assert_eq!(jm.get("last_idem"), Some(&ScriptValue::Str(j_op1.clone())));

        // Cross-resource ack isolation: lua-sched CANNOT ack js-sched's dispatch!
        let js_dispatch_id = jm.get("last_dispatch_id").unwrap().clone();
        let cross_err = mgr2
            .call_export("lua-sched", "tryForeignAck", vec![js_dispatch_id])
            .expect_err("foreign resource must be denied acking another resource's task");
        assert!(
            cross_err.to_string().contains("cannot acknowledge"),
            "unexpected error: {cross_err}"
        );

        let snap2 = svc2.inspect();
        assert_eq!(snap2.running_jobs, 2);
        assert_eq!(snap2.cancelled_jobs, 2);

        // Flush Running state to SQLite WAL and shut down WITHOUT acking (simulating crash/restart).
        svc2.flush().unwrap();
        svc2.shutdown().unwrap();
        (l_op1, j_op1)
    };

    // Boot 3 (now = 66_000): startup recovery re-queues BOTH unacked Running jobs with the
    // EXACT SAME operation_id / idempotency_key; after 2s retry backoff, both retry and ack cleanly!
    {
        let (svc3, rep3) = SharedPersistentTaskService::open(&db_path, 66_000).unwrap();
        svc3.set_clock_override(Some(68_000));
        assert_eq!(
            rep3.in_flight_requeued, 2,
            "both unacked Lua and JS tasks must be re-queued on restart recovery"
        );

        let mut mgr3 = ResourceManager::new(&root, common::roomy_lua());
        mgr3.set_persistent_task_bridge(Some(svc3.as_bridge()));
        let _ = mgr3.refresh();
        mgr3.start("lua-sched").unwrap();
        mgr3.start("js-sched").unwrap();

        // Enable explicit ack mode on retry.
        mgr3.call_export("lua-sched", "setAckMode", vec![ScriptValue::Bool(true)])
            .unwrap();
        mgr3.call_export("js-sched", "setAckMode", vec![ScriptValue::Bool(true)])
            .unwrap();

        // Backoff (2_000 ms from 66_000 -> 68_000) must be strictly honored.
        assert!(
            svc3.step_with_resource_manager(&mut mgr3, 67_999).is_empty(),
            "retry backoff must not fire early"
        );

        // Step at 68_000 -> both retry with attempt=2, is_retry=true, SAME operation_id, and ack cleanly!
        let retry_res = svc3.step_with_resource_manager(&mut mgr3, 68_000);
        assert_eq!(retry_res.len(), 2);
        assert!(retry_res.iter().all(|r| r.succeeded && r.attempt == 2));

        let lua_st = mgr3.call_export("lua-sched", "inspectLua", vec![]).unwrap();
        let ScriptValue::Map(lm) = lua_st else {
            panic!("expected lua inspect map");
        };
        assert_eq!(lm.get("calls"), Some(&ScriptValue::Int(1)));
        assert_eq!(lm.get("first_attempt"), Some(&ScriptValue::Int(2)));
        assert_eq!(lm.get("first_retry"), Some(&ScriptValue::Bool(true)));
        assert_eq!(
            lm.get("first_op"),
            Some(&ScriptValue::Str(lua_attempt1_op.clone())),
            "Lua retry after unacked restart MUST keep exact same operation_id"
        );
        assert_eq!(
            lm.get("state"),
            Some(&ScriptValue::Str("completed".to_owned())),
            "Lua explicit AckPersistentTask must complete the task"
        );

        let js_st = mgr3.call_export("js-sched", "inspectJs", vec![]).unwrap();
        let ScriptValue::Map(jm) = js_st else {
            panic!("expected js inspect map");
        };
        assert_eq!(jm.get("calls"), Some(&ScriptValue::Int(1)));
        assert_eq!(jm.get("last_attempt"), Some(&ScriptValue::Int(2)));
        assert_eq!(jm.get("last_retry"), Some(&ScriptValue::Bool(true)));
        assert_eq!(
            jm.get("last_op"),
            Some(&ScriptValue::Str(js_attempt1_op.clone())),
            "JS retry after unacked restart MUST keep exact same operation_id"
        );
        assert_eq!(
            jm.get("state"),
            Some(&ScriptValue::Str("completed".to_owned())),
            "JS explicit AckPersistentTask must complete the task"
        );

        let snap3 = svc3.inspect();
        assert_eq!(snap3.completed_jobs, 2);
        assert_eq!(snap3.running_jobs, 0);
        assert_eq!(snap3.cancelled_jobs, 2);

        svc3.flush().unwrap();
        svc3.shutdown().unwrap();
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn f12_and_f13_transactional_startup_rollback_preserves_r01_and_purges_tasks_and_typed_schemas() {
    let root = unique_temp_dir("f12_f13_rollback");
    let db_path = root.join("rollback.db");

    // Dependency resource `dep-a`: declares a typed event AND schedules a persistent task during load.
    let dep_a = root.join("dep-a");
    fs::create_dir_all(&dep_a).unwrap();
    fs::write(
        dep_a.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "dep-a"
version = "1.0.0"

[scripts]
server = ["main.lua"]

[[events]]
name = "depa:ping"
direction = "c2s"
version = 1
args = [ { name = "seq", type = "int", required = true } ]
"#,
    )
    .unwrap();
    fs::write(
        dep_a.join("main.lua"),
        r#"
SchedulePersistentTask(
    "depa.boot_job",
    { kind = "one_time", run_at_utc_ms = 50000 },
    "onBoot",
    { from = "dep-a" }
)
exports("onBoot", function(_) return true end)
"#,
    )
    .unwrap();

    // Dependent resource `broken-b`: depends on `dep-a` and fails during top-level execution.
    let broken_b = root.join("broken-b");
    fs::create_dir_all(&broken_b).unwrap();
    fs::write(
        broken_b.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "broken-b"
version = "1.0.0"
dependencies = ["dep-a >=1.0.0"]

[scripts]
server = ["main.lua"]
"#,
    )
    .unwrap();
    fs::write(broken_b.join("main.lua"), "error('intentional startup failure')\n").unwrap();

    // Healthy independent resource `healthy-c`: verifies normal stop/start keeps persisted jobs intact.
    let healthy_c = root.join("healthy-c");
    fs::create_dir_all(&healthy_c).unwrap();
    fs::write(
        healthy_c.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "healthy-c"
version = "1.0.0"

[scripts]
server = ["main.lua"]
"#,
    )
    .unwrap();
    fs::write(
        healthy_c.join("main.lua"),
        r#"
exports("arm", function()
    SchedulePersistentTask(
        "healthy.job",
        { kind = "one_time", run_at_utc_ms = 80000 },
        "runJob",
        { ok = true }
    )
end)
exports("runJob", function(_) return true end)
"#,
    )
    .unwrap();

    let (svc, _) = SharedPersistentTaskService::open(&db_path, 1_000).unwrap();
    svc.set_clock_override(Some(1_000));

    let mut mgr = ResourceManager::new(&root, common::roomy_lua());
    mgr.set_persistent_task_bridge(Some(svc.as_bridge()));
    let (count, errs) = mgr.refresh();
    assert_eq!(count, 3, "errs: {errs:?}");

    // 1. Starting `broken-b` stages `[dep-a, broken-b]`, loads `dep-a` (registering typed event +
    //    scheduling persistent task), then fails on `broken-b` and MUST roll back `dep-a` completely!
    let start_err = mgr
        .start("broken-b")
        .expect_err("broken-b startup must fail and trigger transactional rollback");
    assert!(
        start_err.to_string().contains("intentional startup failure"),
        "unexpected error: {start_err}"
    );
    assert!(
        !mgr.catalog().is_running("dep-a"),
        "R01 rollback must leave dep-a stopped"
    );
    assert!(
        !mgr.catalog().is_running("broken-b"),
        "R01 rollback must leave broken-b stopped"
    );
    assert!(
        mgr.typed_events().get("depa:ping").is_none(),
        "M2-F12-01 rollback must unregister dep-a typed event schema"
    );
    assert_eq!(
        svc.inspect().total_jobs,
        0,
        "M2-F13-01 rollback must purge dep-a persistent task so failed startup leaks zero jobs"
    );

    // 2. Starting `healthy-c` cleanly, scheduling a job, and stopping it MUST preserve the job!
    mgr.start("healthy-c").unwrap();
    mgr.call_export("healthy-c", "arm", vec![]).unwrap();
    assert_eq!(svc.inspect().total_jobs, 1);
    mgr.stop("healthy-c").unwrap();
    assert_eq!(
        svc.inspect().total_jobs,
        1,
        "normal resource stop must NOT purge persisted tasks"
    );

    svc.flush().unwrap();
    svc.shutdown().unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn f12_lua_typed_events_register_trigger_client_s2c_and_optional_field_compat() {
    let root = unique_temp_dir("f12_lua_client_typed");
    let res_dir = root.join("lua-typed");
    fs::create_dir_all(res_dir.join("server")).unwrap();
    fs::create_dir_all(res_dir.join("client")).unwrap();
    fs::write(
        res_dir.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "lua-typed"
version = "1.0.0"

[scripts]
server = ["server/main.lua"]
client = ["client/main.lua"]

[events]
strict = true

[[events]]
name = "inv:use"
direction = "c2s"
version = 2
min_version = 1
args = [
  { name = "slot", type = "int", required = true, min = 1, max = 40 },
  { name = "note", type = "string", required = false, max_len = 32 },
  { name = "meta", type = "object", required = false, fields = [
      { name = "zone", type = "string", required = true, min_len = 1, max_len = 16 }
    ] }
]

[[events]]
name = "inv:result"
direction = "s2c"
version = 1
args = [
  { name = "ok", type = "bool", required = true },
  { name = "slot", type = "int", required = true, min = 1, max = 40 },
  { name = "detail", type = "object", required = false, fields = [
      { name = "code", type = "string", required = true }
    ] }
]
"#,
    )
    .unwrap();
    fs::write(
        res_dir.join("server/main.lua"),
        r#"
local typed_hits = 0
local local_hits = 0
local last_slot = 0
local last_note = "unset"
local last_src = 0

RegisterTypedNetEvent("inv:use", function(payload, src)
    typed_hits = typed_hits + 1
    last_slot = payload.slot
    last_note = payload.note or "omitted"
    last_src = src
    TriggerTypedClientEvent("inv:result", src, {
        ok = true,
        slot = payload.slot,
        detail = { code = "USED" }
    })
end)

AddEventHandler("inv:use", function(v)
    local_hits = local_hits + (v or 0)
end)

exports("emitUndeclared", function()
    TriggerTypedClientEvent("inv:undeclared", -1, { x = 1 })
end)

exports("stats", function()
    return {
        typed_hits = typed_hits,
        local_hits = local_hits,
        last_slot = last_slot,
        last_note = last_note,
        last_src = last_src,
    }
end)
"#,
    )
    .unwrap();
    fs::write(
        res_dir.join("client/main.lua"),
        r#"
local client_hits = 0
local last_code = "none"

RegisterTypedNetEvent("inv:result", function(payload)
    client_hits = client_hits + 1
    last_code = (payload.detail and payload.detail.code) or "omitted"
end)

exports("sendUse", function(slot)
    TriggerTypedServerEvent("inv:use", { slot = slot })
end)

exports("sendUndeclared", function()
    TriggerTypedServerEvent("inv:nope", { a = 1 })
end)

exports("clientStats", function()
    return { hits = client_hits, code = last_code }
end)
"#,
    )
    .unwrap();

    // 1. Server-side Lua RegisterTypedNetEvent + TriggerTypedClientEvent + strict mode + local isolation.
    let mut mgr = ResourceManager::new(&root, common::roomy_lua());
    let (count, errs) = mgr.refresh();
    assert_eq!(count, 1, "errs: {errs:?}");
    mgr.start("lua-typed").unwrap();

    // Local event must NOT trigger RegisterTypedNetEvent.
    mgr.dispatch_server_hook("inv:use", None, vec![ScriptValue::Int(5)])
        .unwrap();
    let st0 = mgr.call_export("lua-typed", "stats", vec![]).unwrap();
    let ScriptValue::Map(m0) = st0 else {
        panic!("expected map");
    };
    assert_eq!(m0.get("typed_hits"), Some(&ScriptValue::Int(0)));
    assert_eq!(m0.get("local_hits"), Some(&ScriptValue::Int(5)));

    // Optional-field backward compatibility (omit optional `note` and `meta` in v1 positional call).
    let pos_bytes = encode_script_args(&[ScriptValue::Int(12)]).unwrap();
    mgr.dispatch_client_net_event(PlayerId(9), "inv:use", &pos_bytes)
        .expect("positional v1 call with omitted optional fields must succeed");
    let flush = mgr.drain_flush();
    assert_eq!(flush.outbound_events.len(), 1);
    let st1 = mgr.call_export("lua-typed", "stats", vec![]).unwrap();
    let ScriptValue::Map(m1) = st1 else {
        panic!("expected map");
    };
    assert_eq!(m1.get("typed_hits"), Some(&ScriptValue::Int(1)));
    assert_eq!(m1.get("last_slot"), Some(&ScriptValue::Int(12)));
    assert_eq!(
        m1.get("last_note"),
        Some(&ScriptValue::Str("omitted".to_owned()))
    );
    assert_eq!(m1.get("last_src"), Some(&ScriptValue::Int(9)));

    // Strict mode blocks TriggerTypedClientEvent for undeclared event.
    let strict_err = mgr
        .call_export("lua-typed", "emitUndeclared", vec![])
        .expect_err("strict mode must reject undeclared Lua TriggerTypedClientEvent");
    assert!(strict_err.to_string().contains("undeclared"));

    // 2. Client-side LuaScriptRuntime: TriggerTypedServerEvent + inbound S2C validation + nested error path!
    let mut ccat = ResourceCatalog::new(&root);
    let _ = ccat.refresh();
    let bundle = ccat.start_with_deps("lua-typed").unwrap().pop().unwrap();
    let host = InMemoryHostApi::new();
    let mut client_lua = LuaScriptRuntime::new(ScriptSide::Client, LuaSandboxConfig::default());
    client_lua.load_resource(&bundle, &host).unwrap();

    // Valid outbound TriggerTypedServerEvent from Lua client.
    client_lua
        .call_export("lua-typed", "sendUse", vec![ScriptValue::Int(7)], &host)
        .unwrap();
    let out = host.drain_outbound_events();
    assert_eq!(out.len(), 1);
    assert!(matches!(&out[0], OutboundEvent::Server { name, .. } if name == "inv:use"));

    // Strict mode rejects undeclared client TriggerTypedServerEvent.
    assert!(
        client_lua
            .call_export("lua-typed", "sendUndeclared", vec![], &host)
            .is_err()
    );

    // Malformed inbound S2C event (missing required nested `detail.code`) is rejected BEFORE client Lua runs!
    let mut bad_s2c = BTreeMap::new();
    bad_s2c.insert("ok".to_owned(), ScriptValue::Bool(true));
    bad_s2c.insert("slot".to_owned(), ScriptValue::Int(7));
    bad_s2c.insert("detail".to_owned(), ScriptValue::Map(BTreeMap::new()));
    let s2c_err = client_lua
        .dispatch_event(
            &ScriptEvent {
                name: "inv:result".to_owned(),
                source: Some(PlayerId::SERVER),
                args: vec![encode_typed_event_envelope(1, bad_s2c)],
            },
            &host,
        )
        .expect_err("malformed S2C event must fail pre-handler validation on Lua client");
    assert!(
        s2c_err.to_string().contains("detail.code"),
        "expected nested field path detail.code, got: {s2c_err}"
    );

    // Valid S2C envelope from server (captured in `flush`) delivers cleanly to client Lua `RegisterTypedNetEvent`!
    let OutboundEvent::Client { args: s2c_args, .. } = &flush.outbound_events[0] else {
        panic!("expected Client outbound event");
    };
    client_lua
        .dispatch_event(
            &ScriptEvent {
                name: "inv:result".to_owned(),
                source: Some(PlayerId::SERVER),
                args: s2c_args.clone(),
            },
            &host,
        )
        .expect("valid S2C envelope must deliver to Lua client RegisterTypedNetEvent");
    let cst = client_lua
        .call_export("lua-typed", "clientStats", vec![], &host)
        .unwrap();
    let ScriptValue::Map(cm) = cst else {
        panic!("expected clientStats map");
    };
    assert_eq!(cm.get("hits"), Some(&ScriptValue::Int(1)));
    assert_eq!(cm.get("code"), Some(&ScriptValue::Str("USED".to_owned())));

    let _ = fs::remove_dir_all(&root);
}
