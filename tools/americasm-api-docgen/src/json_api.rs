//! Machine-readable API and SDK reference (`americasm-api.json`) for tools, editor plugins
//! and the website: every scripting function, built-in event, typed resource export and
//! named game native, plus where the SDK files live. Same source as the Markdown and stubs.

use serde_json::{Value, json};

use americasm_scripting::ApiDocEntry;

use crate::ResourceExportsEntry;
use crate::events::BuiltinEvent;
use crate::named_natives::{self, NamedNative};
use crate::shapes::{self, Slot};

/// File name inside the output folder.
pub const JSON_FILE: &str = "americasm-api.json";

/// Version of this file's layout. Bump it when a field is renamed or removed.
pub const SCHEMA_VERSION: u32 = 1;

/// Fields added without changing existing ones (readers of `schemaVersion` 1 keep working).
/// `schemaRevision` counts these additions.
pub const SCHEMA_REVISION: u32 = 2;

/// `returnValues` entries for a `returns` string, with names and table types where known.
fn return_values(owner: &str, returns: &str) -> Vec<Value> {
    let names = shapes::RETURN_NAMES
        .iter()
        .find(|(n, _)| *n == owner)
        .map(|(_, v)| *v);
    shapes::parse_returns(returns)
        .into_iter()
        .enumerate()
        .map(|(i, r)| {
            let (name, description) = match names.and_then(|v| v.get(i)) {
                Some((n, d)) => (*n, *d),
                None => ("", ""),
            };
            let mut v = json!({
                "name": if r.variadic { "..." } else { name },
                "type": r.ty,
                "optional": r.optional,
                "variadic": r.variadic,
                "description": description,
            });
            if let Some(t) = shapes::type_at(Slot::Return(owner, i)) {
                v["typeRef"] = json!(t);
            }
            v
        })
        .collect()
}

/// `returnValues` of a named native: its own result (if any), then its out-values.
fn native_return_values(ret: Option<&str>, outs: &[&str]) -> Vec<Value> {
    ret.map(|t| json!({ "name": "result", "type": t }))
        .into_iter()
        .chain(
            outs.iter()
                .enumerate()
                .map(|(i, t)| json!({ "name": format!("out{}", i + 1), "type": t })),
        )
        .collect()
}

fn types_json() -> Vec<Value> {
    shapes::TYPES
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "fields": t.fields.iter().map(|f| json!({
                    "name": f.name,
                    "type": f.ty,
                    "optional": f.optional,
                    "description": f.description,
                })).collect::<Vec<_>>(),
            })
        })
        .collect()
}

/// Other names a script can call a function by (same behaviour).
const ALIASES: &[(&str, &[&str])] = &[(
    "AddTextComponentString",
    &[
        "AddTextComponentSubstringPlayerName",
        "AddTextComponentSubstringPlainText",
        "AddTextComponentSubstringWebsite",
        "AddTextComponentSubstringKeyboardDisplay",
    ],
)];

/// Published file names (minified) made from the full JSON: everything, everything but the
/// natives, and only the natives.
pub const PUBLISH_FULL: &str = "sdk.json";
pub const PUBLISH_CORE: &str = "sdk-core.json";
pub const PUBLISH_NATIVES: &str = "sdk-natives.json";

/// True when a parameter may be left out: `name?`, `type?` or a description that says so.
fn is_optional(name: &str, ty: &str, description: &str) -> bool {
    name.ends_with('?')
        || ty.ends_with('?')
        || description.starts_with("Optional")
        || description.starts_with("(optional")
        || description.starts_with("Defaults to")
}

/// Placeholder parameter names of unresearched natives: `p0`, `p1`, ...
fn is_placeholder(name: &str) -> bool {
    let rest = name.trim_end_matches('?');
    rest.len() > 1 && rest.starts_with('p') && rest[1..].chars().all(|c| c.is_ascii_digit())
}

/// SDK files published next to the JSON, relative to the repository root.
const SDK_FILES: &[(&str, &str)] = &[
    ("lua", "sdk/americasm_natives.lua"),
    ("luaNamedNatives", "sdk/americasm_named_natives.lua"),
    ("typescript", "sdk/americasm.d.ts"),
    ("typescriptToLua", "sdk/typescript"),
    ("csharp", "dotnet/AmericasM.Runtime/API.g.cs"),
    ("markdown", "docs/AMERICASM_LUA_API.md"),
];

/// Renders the reference as pretty-printed JSON ending in a newline. Output is
/// deterministic (no timestamps) so `--check` can compare it.
pub fn render_json(
    version: &str,
    entries: &[ApiDocEntry],
    events: &[BuiltinEvent],
    exports: &[ResourceExportsEntry],
    natives: &[NamedNative],
) -> String {
    let functions: Vec<Value> = entries
        .iter()
        .map(|e| {
            json!({
                "name": e.name,
                "category": e.category,
                "side": e.side,
                "summary": e.summary,
                "params": e.params.iter().map(|p| {
                    let mut v = json!({
                        "name": p.name,
                        "type": p.lua_type,
                        "description": p.description,
                        "optional": is_optional(p.name, p.lua_type, p.description),
                    });
                    if let Some(t) = shapes::type_at(Slot::Param(e.name, p.name)) {
                        v["typeRef"] = json!(t);
                    }
                    v
                }).collect::<Vec<_>>(),
                "returns": e.returns,
                "returnValues": return_values(e.name, e.returns),
                "example": e.example,
                "aliases": ALIASES.iter().find(|(n, _)| *n == e.name).map_or(&[][..], |(_, a)| *a),
                "overloads": shapes::OVERLOADS.iter().find(|(n, _)| *n == e.name).map_or_else(Vec::new, |(_, list)| {
                    list.iter().map(|o| json!({
                        "description": o.description,
                        "params": o.params.iter().map(|(name, ty, optional)| json!({
                            "name": name,
                            "type": ty,
                            "optional": optional,
                        })).collect::<Vec<_>>(),
                        "returns": o.returns,
                        "returnValues": return_values("", o.returns),
                    })).collect::<Vec<_>>()
                }),
            })
        })
        .collect();
    let events: Vec<Value> = events
        .iter()
        .map(|e| {
            json!({
                "name": e.name,
                "side": e.side.tag(),
                "cancellable": e.cancellable,
                "params": e.params.iter().map(|(name, ty)| {
                    let mut v = json!({ "name": name, "type": ty });
                    if let Some(t) = shapes::type_at(Slot::EventParam(e.name, name)) {
                        v["typeRef"] = json!(t);
                    }
                    v
                }).collect::<Vec<_>>(),
                "description": e.description,
            })
        })
        .collect();
    let export_list = |list: &[americasm_resources::ExportSignatureDoc]| -> Vec<Value> {
        list.iter()
            .map(|x| {
                json!({
                    "name": x.name,
                    "params": x.params,
                    "parameters": x.params.iter().map(|p| {
                        let (name, ty, optional) = shapes::parse_export_param(p);
                        json!({ "name": name, "type": ty, "optional": optional })
                    }).collect::<Vec<_>>(),
                    "returns": x.returns,
                    "returnValues": return_values("", &x.returns),
                    "description": x.description,
                })
            })
            .collect()
    };
    let resources: Vec<Value> = exports
        .iter()
        .map(|r| {
            json!({
                "resource": r.resource,
                "version": r.version,
                "description": r.description,
                "server": export_list(&r.server),
                "client": export_list(&r.client),
            })
        })
        .collect();
    let natives: Vec<Value> = natives
        .iter()
        .map(|n| {
            let (params, outs) = named_natives::signature(n);
            // A client function of the same name is installed first, so a script gets that.
            let shadowed = entries
                .iter()
                .any(|e| e.name == n.name && e.side != "server");
            json!({
                "name": n.name,
                "hash": n.hash,
                "side": "client",
                "params": params.iter().map(|(name, ty)| json!({ "name": name, "type": ty })).collect::<Vec<_>>(),
                "returns": named_natives::return_type(n),
                "outReturns": outs,
                "returnValues": native_return_values(named_natives::return_type(n), &outs),
                // Names like p0 mark parameters nobody has researched yet.
                "placeholderParams": params.iter().filter(|(name, _)| is_placeholder(name)).map(|(name, _)| name.as_str()).collect::<Vec<_>>(),
                "shadowedByFunction": shadowed,
            })
        })
        .collect();
    let sdk: serde_json::Map<String, Value> = SDK_FILES
        .iter()
        .map(|(key, path)| {
            (
                (*key).to_owned(),
                json!(format!(
                    "https://github.com/Vonsek/AmericasM/tree/v{version}/{path}"
                )),
            )
        })
        .collect();
    let doc = json!({
        "schemaVersion": SCHEMA_VERSION,
        "schemaRevision": SCHEMA_REVISION,
        "version": version,
        "source": "https://github.com/Vonsek/AmericasM",
        "counts": {
            "functions": functions.len(),
            "events": events.len(),
            "resources": resources.len(),
            "natives": natives.len(),
            "types": shapes::TYPES.len(),
        },
        "sdk": sdk,
        "types": types_json(),
        "functions": functions,
        "events": events,
        "resourceExports": resources,
        "natives": natives,
    });
    let mut out = serde_json::to_string_pretty(&doc).expect("JSON values always serialize");
    out.push('\n');
    out
}

/// The minified files published at `americasm.tech/api/v1/`: the full reference, the same
/// without `natives`, and only the natives (with `schemaVersion` and `version`).
pub fn publish_files(full_json: &str) -> Vec<(&'static str, String)> {
    let full: Value = serde_json::from_str(full_json).expect("render_json makes valid JSON");
    let mut core = full.clone();
    if let Some(map) = core.as_object_mut() {
        map.remove("natives");
    }
    let natives = json!({
        "schemaVersion": full["schemaVersion"],
        "version": full["version"],
        "natives": full["natives"],
    });
    [
        (PUBLISH_FULL, full),
        (PUBLISH_CORE, core),
        (PUBLISH_NATIVES, natives),
    ]
    .into_iter()
    .map(|(name, v)| {
        (
            name,
            serde_json::to_string(&v).expect("JSON values always serialize"),
        )
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use americasm_scripting::BUILTIN_API_DOCS;

    #[test]
    fn json_lists_every_function_and_event() {
        let natives = named_natives::parse_named_natives(
            "\"WaypointRecordingGetCoord\", 0xA36F4C9ED04768BF, \"b\", \"iiV\",\n",
        );
        let text = render_json(
            "4.0.0",
            BUILTIN_API_DOCS,
            crate::events::BUILTIN_EVENTS,
            &[],
            &natives,
        );
        let v: Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(v["schemaVersion"], SCHEMA_VERSION);
        assert_eq!(v["version"], "4.0.0");
        assert_eq!(
            v["functions"].as_array().unwrap().len(),
            BUILTIN_API_DOCS.len()
        );
        assert_eq!(
            v["events"].as_array().unwrap().len(),
            crate::events::BUILTIN_EVENTS.len()
        );
        let native = &v["natives"][0];
        assert_eq!(native["name"], "WaypointRecordingGetCoord");
        assert_eq!(native["returns"], "boolean");
        assert_eq!(native["outReturns"][0], "vector3");
        assert_eq!(native["params"].as_array().unwrap().len(), 2);
        assert!(
            v["sdk"]["typescript"]
                .as_str()
                .unwrap()
                .contains("/v4.0.0/sdk/americasm.d.ts")
        );
        assert!(text.ends_with("}\n"));
        let text_fn = v["functions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == "AddTextComponentString")
            .unwrap();
        assert_eq!(text_fn["aliases"][0], "AddTextComponentSubstringPlayerName");
        let blip = v["functions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == "AddBlipForCoord")
            .unwrap();
        assert_eq!(blip["params"][0]["optional"], false);
        assert_eq!(blip["params"][3]["optional"], true);
        assert_eq!(native["shadowedByFunction"], false);
        assert_eq!(native["returnValues"][0]["type"], "boolean");
        assert_eq!(native["returnValues"][1]["type"], "vector3");
        assert_eq!(v["schemaRevision"], SCHEMA_REVISION);
        assert!(!v["types"].as_array().unwrap().is_empty());
        let find = |name: &str| {
            v["functions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|f| f["name"] == name)
                .unwrap()
                .clone()
        };
        let state = find("GetVehicleState");
        assert_eq!(state["returnValues"][0]["typeRef"], "VehicleState");
        assert_eq!(state["returnValues"][0]["optional"], true);
        assert_eq!(find("GetPlayerCoords")["returnValues"][2]["name"], "z");
        assert!(find("RemoveBlip")["returnValues"].as_array().is_some());
        assert_eq!(
            find("PerformHttpRequest")["overloads"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let explosion = v["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == "explosionEvent")
            .unwrap();
        assert_eq!(explosion["params"][1]["typeRef"], "ExplosionEventData");

        let published = publish_files(&text);
        assert_eq!(published.len(), 3);
        for (name, body) in &published {
            assert!(!body.contains('\n'), "{name} is minified");
            let p: Value = serde_json::from_str(body).unwrap();
            assert_eq!(p["version"], "4.0.0");
        }
        let core: Value = serde_json::from_str(&published[1].1).unwrap();
        assert!(core.get("natives").is_none());
        let nat: Value = serde_json::from_str(&published[2].1).unwrap();
        assert_eq!(nat["natives"][0]["name"], "WaypointRecordingGetCoord");
    }

    #[test]
    fn every_function_name_is_listed_once() {
        let mut seen = std::collections::HashSet::new();
        for e in BUILTIN_API_DOCS {
            assert!(seen.insert(e.name), "{} is documented twice", e.name);
        }
    }

    #[test]
    fn placeholders_are_p_and_digits() {
        assert!(is_placeholder("p0"));
        assert!(is_placeholder("p12"));
        assert!(!is_placeholder("ped"));
        assert!(!is_placeholder("p"));
    }
}
