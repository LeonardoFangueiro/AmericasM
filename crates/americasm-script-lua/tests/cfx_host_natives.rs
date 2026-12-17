//! The FiveM client natives the client answers (`CFX_HOST_NATIVES`): every name is a client
//! global, entity arguments reach the client as handles, and without an answer the script gets
//! the name's default.

use std::collections::BTreeMap;
use std::fs;
use std::sync::{Arc, Mutex};

use americasm_resources::ResourceBundle;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_script_lua::{CFX_HOST_NATIVES, CfxArg, CfxHost, EntityHandles, LuaScriptRuntime};
use americasm_scripting::{InMemoryHostApi, ScriptRuntime, ScriptSide, ScriptValue};

const CAR: [u64; 2] = [0x55, 0x66];
const PED: [u64; 2] = [0x77, 0x88];

/// Records every call and answers `[name, args...]` with entities as `"E<lo>"`.
struct Recorder(Mutex<Vec<String>>);

impl CfxHost for Recorder {
    fn call(&self, name: &str, args: &[CfxArg]) -> Option<Vec<ScriptValue>> {
        let parts: Vec<String> = args
            .iter()
            .map(|a| match a {
                CfxArg::Entity(h) => format!("E{:x}", h[0]),
                CfxArg::Value(v) => format!("{v:?}"),
            })
            .collect();
        self.0
            .lock()
            .unwrap()
            .push(format!("{name}({})", parts.join(",")));
        if name == "MumbleIsActive" {
            return Some(vec![ScriptValue::Bool(true)]);
        }
        Some(vec![ScriptValue::Int(7), ScriptValue::Str("x".into())])
    }
}

fn load(
    script: &str,
    host: Option<Arc<Recorder>>,
) -> (LuaScriptRuntime, InMemoryHostApi, std::path::PathBuf) {
    load_with(script, host, "")
}

fn load_with(
    script: &str,
    host: Option<Arc<Recorder>>,
    manifest_extra: &str,
) -> (LuaScriptRuntime, InMemoryHostApi, std::path::PathBuf) {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "am_cfx_host_{}_{}_{}",
        std::process::id(),
        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(dir.join("client")).unwrap();
    fs::write(
        dir.join("resource.toml"),
        format!(
            "[resource]\nname = \"cfxhost\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"client/main.lua\"]\n{manifest_extra}"
        ),
    )
    .unwrap();
    fs::write(dir.join("client/main.lua"), script).unwrap();
    let api = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Client,
        LuaSandboxConfig {
            hard_budget_us: 200_000,
            ..LuaSandboxConfig::default()
        },
    );
    if let Some(h) = host {
        rt.set_cfx_host(Some(h));
    }
    let mut handles = EntityHandles::default();
    handles.vehicles.insert(88, CAR);
    handles.peds.insert(3, PED);
    rt.set_entity_handles(handles);
    rt.load_resource(&ResourceBundle::load_from_dir(&dir).unwrap(), &api)
        .unwrap();
    (rt, api, dir)
}

fn probe(rt: &mut LuaScriptRuntime, api: &InMemoryHostApi) -> BTreeMap<String, ScriptValue> {
    match rt.call_export("cfxhost", "probe", vec![], api).unwrap() {
        ScriptValue::Map(m) => m,
        other => panic!("probe: {other:?}"),
    }
}

#[test]
fn every_host_native_is_a_client_global() {
    let names: Vec<String> = CFX_HOST_NATIVES
        .iter()
        .map(|(n, _, _)| format!("'{n}'"))
        .collect();
    let script = format!(
        "exports('probe', function() local missing = {{}} for _, n in ipairs({{{}}}) do \
         if type(_G[n]) ~= 'function' then missing[#missing + 1] = n end end \
         return {{ missing = table.concat(missing, ' ') }} end)",
        names.join(",")
    );
    let (mut rt, api, dir) = load(&script, None);
    let m = probe(&mut rt, &api);
    assert_eq!(m.get("missing"), Some(&ScriptValue::Str(String::new())));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn without_the_client_every_name_gives_its_default() {
    let (mut rt, api, dir) = load(
        "exports('probe', function() return { active = MumbleIsActive(), \
         peds = GetPedDensityMultiplier(), range = GetAmbientVehicleRangeMultiplier(), \
         cx = select(2, GetNuiCursorPosition()), \
         dirLen = #(select(2, GetWorldCoordFromScreenCoord(0.5, 0.5))) } end)",
        None,
    );
    let m = probe(&mut rt, &api);
    assert_eq!(m.get("active"), Some(&ScriptValue::Bool(false)));
    // Density multipliers answer one (the game's neutral value) without the client.
    assert_eq!(m.get("peds"), Some(&ScriptValue::Float(1.0)));
    assert_eq!(m.get("range"), Some(&ScriptValue::Float(1.0)));
    // Two-value natives still give two values, so `local x, y = ...` keeps working.
    assert_eq!(m.get("cx"), Some(&ScriptValue::Int(0)));
    assert_eq!(m.get("dirLen"), Some(&ScriptValue::Int(3)));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn calls_reach_the_client_with_values() {
    let rec = Arc::new(Recorder(Mutex::new(Vec::new())));
    let (mut rt, api, dir) = load(
        "exports('probe', function() MumbleSetActive(false) return { active = MumbleIsActive() } end)",
        Some(rec.clone()),
    );
    let m = probe(&mut rt, &api);
    assert_eq!(m.get("active"), Some(&ScriptValue::Bool(true)));
    assert_eq!(
        *rec.0.lock().unwrap(),
        ["MumbleSetActive(Bool(false))", "MumbleIsActive()"]
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn nui_zindex_keep_input_and_manual_loading_screen() {
    let (mut rt, api, dir) = load_with(
        r#"exports('probe', function()
            local before = IsNuiFocusKeepingInput()
            SetNuiFocusKeepInput(true)
            SetNuiFocus(true, true)
            local after = IsNuiFocusKeepingInput()
            SetNuiZindex(42)
            SetNuiZindex(7)
            SetManualShutdownLoadingScreenNui(true)
            return { before = before, after = after }
        end)"#,
        None,
        "[capabilities]\nnui = true\n",
    );
    let m = probe(&mut rt, &api);
    assert_eq!(m.get("before"), Some(&ScriptValue::Bool(false)));
    assert_eq!(m.get("after"), Some(&ScriptValue::Bool(true)));
    rt.tick(16, &api).unwrap();
    assert_eq!(
        api.drain_nui_zindex_updates(),
        vec![("cfxhost".to_owned(), 7)]
    );
    let ops = api.drain_loading_screen_ops();
    assert!(
        ops.iter()
            .any(|(_, op)| *op == americasm_scripting::LoadingScreenOp::SetManual(true)),
        "{ops:?}"
    );
    // A restart forgets the old "keep input" choice.
    rt.unload_resource_with_host("cfxhost", &api).unwrap();
    rt.load_resource(&ResourceBundle::load_from_dir(&dir).unwrap(), &api)
        .unwrap();
    let m = probe(&mut rt, &api);
    assert_eq!(m.get("before"), Some(&ScriptValue::Bool(false)));
    let _ = fs::remove_dir_all(dir);
}
