//! Natives that take an entity by pointer (`DELETE_*`, `SET_*_AS_NO_LONGER_NEEDED`): the client
//! passes the handle in a buffer the native may clear, and refuses them for any entity the
//! multiplayer sync drives.

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use americasm_resources::ResourceBundle;
use americasm_script_lua::{
    EntityHandles, LuaScriptRuntime, NativeArg, NativeHost, NativeResult,
    sandbox::LuaSandboxConfig,
};
use americasm_scripting::{InMemoryHostApi, ScriptRuntime, ScriptSide, ScriptValue};

const MAKE_MINE: u64 = 0x1111;
const MAKE_PROP: u64 = 0x2222;
const DELETE_ENTITY: u64 = 0x42E6_5B68_B32C_7387;
const SET_PED_AS_NO_LONGER_NEEDED: u64 = 0xC9AB_631C_DA6A_22BD;

/// The compatibility resource: the one that ships the named-native table.
fn compat_dir() -> PathBuf {
    let resources = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../resources");
    fs::read_dir(&resources)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|d| d.join("client/natives_named.lua").is_file())
        .expect("the resource with client/natives_named.lua")
}

const PROBE_LUA: &str = r#"
exports("probe", function()
    local mine = InvokeNativeHandle(0x1111)
    local cleared = DeleteEntity(mine)
    local ret, out = InvokeNative(0x42E65B68B32C7387, PointerValueHandle(mine))
    local car = Compat.VEHICLE_HANDLE_BASE + 88
    local carOk, carErr = pcall(DeleteEntity, car)
    local pedOk = pcall(SetPedAsNoLongerNeeded, 9)
    local prop = InvokeNativeHandle(0x2222)
    local propOk = pcall(InvokeNative, 0x42E65B68B32C7387, PointerValueHandle(prop))
    local badOk = pcall(PointerValueHandle, 5)
    return {
        cleared = cleared,
        ret = ret,
        outIsHandle = type(out) == "table" and out[1] == 0 and out[2] == 0,
        carOk = carOk, carErr = tostring(carErr),
        pedOk = pedOk, propOk = propOk, badOk = badOk,
    }
end)
"#;

#[test]
fn delete_entity_passes_the_handle_by_pointer_and_spares_synced_entities() {
    let dir = std::env::temp_dir().join(format!(
        "am_entity_release_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(dir.join("client")).unwrap();
    fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"release-probe\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"client/a.lua\", \"client/b.lua\", \"client/c.lua\", \"client/d.lua\", \"client/main.lua\"]\n",
    )
    .unwrap();
    let compat = compat_dir();
    for (from, to) in [
        ("shared/compat.lua", "client/a.lua"),
        ("client/compat.lua", "client/b.lua"),
        ("client/natives_named.lua", "client/c.lua"),
        ("client/install.lua", "client/d.lua"),
    ] {
        fs::copy(compat.join(from), dir.join(to)).unwrap();
    }
    fs::write(dir.join("client/main.lua"), PROBE_LUA).unwrap();

    let calls: Arc<Mutex<Vec<(u64, Vec<NativeArg>)>>> = Arc::default();
    let seen = Arc::clone(&calls);
    let native_host: NativeHost = Arc::new(move |hash, args: &[NativeArg], _s, _n| {
        seen.lock().unwrap().push((hash, args.to_vec()));
        let mut res = NativeResult::default();
        match hash {
            MAKE_MINE => res.ret[..2].copy_from_slice(&[0x31, 0x32]),
            MAKE_PROP => res.ret[..2].copy_from_slice(&[0x99, 0xAA]),
            // The game clears the handle it deleted.
            DELETE_ENTITY => res.outs = vec![[0, 0]],
            _ => {}
        }
        Ok(res)
    });

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Client,
        LuaSandboxConfig {
            hard_budget_us: 200_000,
            ..Default::default()
        },
    );
    rt.set_native_host(Some(native_host), None, 1);
    let mut handles = EntityHandles::default();
    handles.vehicles.insert(88, [0x55, 0x66]);
    handles.peds.insert(9, [0x77, 0x88]);
    handles.synced_other.push([0x99, 0xAA]);
    rt.set_entity_handles(handles);
    rt.load_resource(&ResourceBundle::load_from_dir(&dir).unwrap(), &host)
        .unwrap();
    rt.reset_native_tick_budget();
    let m = match rt
        .call_export("release-probe", "probe", vec![], &host)
        .unwrap()
    {
        ScriptValue::Map(m) => m,
        other => panic!("probe: {other:?}"),
    };
    let _ = fs::remove_dir_all(dir);

    // A script's own entity: the handle goes in by pointer and comes back cleared.
    assert_eq!(m.get("cleared"), Some(&ScriptValue::Int(0)), "{m:?}");
    assert_eq!(m.get("outIsHandle"), Some(&ScriptValue::Bool(true)), "{m:?}");
    let deletes: Vec<Vec<NativeArg>> = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(h, _)| *h == DELETE_ENTITY || *h == SET_PED_AS_NO_LONGER_NEEDED)
        .map(|(_, a)| a.clone())
        .collect();
    assert_eq!(
        deletes,
        vec![
            vec![NativeArg::InOutHandle([0x31, 0x32])],
            vec![NativeArg::InOutHandle([0x31, 0x32])],
        ],
        "only the script's own entity reaches the game"
    );
    // Synced cars, players' characters and other synced entities are refused.
    assert_eq!(m.get("carOk"), Some(&ScriptValue::Bool(false)));
    let ScriptValue::Str(err) = &m["carErr"] else {
        panic!("carErr: {m:?}")
    };
    assert!(err.contains("multiplayer sync"), "{err}");
    assert_eq!(m.get("pedOk"), Some(&ScriptValue::Bool(false)));
    assert_eq!(m.get("propOk"), Some(&ScriptValue::Bool(false)));
    // Only a handle (or nil) goes into PointerValueHandle.
    assert_eq!(m.get("badOk"), Some(&ScriptValue::Bool(false)));
}
