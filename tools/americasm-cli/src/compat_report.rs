//! `--report` of the resource import command: how ready imported Lua resources are to run here.
//!
//! For each resource it lists the global functions its client, server and shared scripts call
//! (`PascalCase` names and `Table.Name` calls on `PascalCase` tables such as `Utils.Wait`),
//! drops the ones the resource defines itself, and checks the rest against the functions a real
//! client or server Lua VM offers: the runtime's own globals plus, when its folder is found,
//! compat layer (`COMPAT_RESOURCE`) converted resources import. The score is the share of
//! distinct called names that exist on the side they are called from.
//!
//! Each called name gets one of three states: mapped (a global with FiveM behaviour exists),
//! raw (only on the client, a game native with that FiveM name exists in the compat layer's
//! `client/natives_named.lua`, called by hash with unverified behaviour) or missing.
//! [`CorpusFixture`] keeps the called names of a fixed set of popular FiveM resources so a
//! test can fail when the mapped share of that corpus goes down.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use americasm_resources::fxmanifest::convert_fxmanifest_dir;
use americasm_resources::{ResourceBundle, ResourceManifest};
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_scripting::{InMemoryHostApi, ScriptRuntime, ScriptSide, ScriptValue};

/// Name of the compat layer resource folder.
pub const COMPAT_RESOURCE: &str = "americasm-compat-fivem";
const PROBE_RESOURCE: &str = "americasm-compat-probe";
/// Largest script read for the scan.
const MAX_SCRIPT_BYTES: u64 = 4 * 1024 * 1024;

/// Global functions a Lua VM offers on each side.
#[derive(Clone, Debug, Default)]
pub struct KnownGlobals {
    pub client: BTreeSet<String>,
    pub server: BTreeSet<String>,
    /// Whether the compat layer was loaded into the probe.
    pub with_compat: bool,
    /// Extra folders holding the resources `@resource/file` imports point at (the compat
    /// layer's resources folder); a resource's own parent folder is always searched.
    pub import_roots: Vec<PathBuf>,
    /// Client game natives with a FiveM name (`client/natives_named.lua`): they exist in a game
    /// client VM but the probe has no game, so they are reported apart as raw.
    pub raw_client: BTreeSet<String>,
}

/// How a called name is served.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum CallState {
    /// A global exists on every side the name is called from.
    Mapped,
    /// Missing as a global, but a raw game native of that name exists on the client (the only
    /// side it is missing on).
    Raw,
    /// Nothing of that name exists.
    Missing,
}

impl CallState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mapped => "mapped",
            Self::Raw => "raw",
            Self::Missing => "missing",
        }
    }
}

/// One distinct name a resource calls.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CalledName {
    pub name: String,
    /// `client`, `server` or `client+server`: where it is called from.
    pub side: &'static str,
    pub calls: u32,
}

impl CalledName {
    /// Its state against `known`.
    pub fn state(&self, known: &KnownGlobals) -> CallState {
        let on_client = self.side != "server";
        let on_server = self.side != "client";
        let miss_client = on_client && !known.client.contains(&self.name);
        let miss_server = on_server && !known.server.contains(&self.name);
        if !(miss_client || miss_server) {
            CallState::Mapped
        } else if miss_client && !miss_server && known.raw_client.contains(&self.name) {
            CallState::Raw
        } else {
            CallState::Missing
        }
    }
}

/// Names of the raw client natives in a compat layer folder (empty when the file is absent).
pub fn load_named_natives(compat_dir: &Path) -> BTreeSet<String> {
    let Ok(text) = fs::read_to_string(compat_dir.join("client").join("natives_named.lua")) else {
        return BTreeSet::new();
    };
    text.lines()
        .filter_map(|l| {
            let rest = l.strip_prefix('"')?;
            let (name, tail) = rest.split_once('"')?;
            tail.trim_start()
                .starts_with(", 0x")
                .then(|| name.to_owned())
        })
        .collect()
}

/// One called name the runtime does not offer as a mapped global.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MissingCall {
    pub name: String,
    /// `client`, `server` or `client+server`.
    pub side: &'static str,
    /// Calls across the resource's scripts.
    pub calls: u32,
    /// A raw game native of that name exists on the client (behaviour unverified).
    pub raw: bool,
}

/// Readiness of one resource.
#[derive(Clone, Debug)]
pub struct ResourceCompat {
    pub name: String,
    pub dir: PathBuf,
    /// Distinct called names found, per side they are called from.
    pub called: usize,
    /// Of those, how many exist on that side (mapped).
    pub known: usize,
    /// Of those, how many are only raw client game natives.
    pub raw: usize,
    /// Every distinct called name, sorted by name.
    pub names: Vec<CalledName>,
    /// Names that are not mapped (raw and missing), most called first.
    pub missing: Vec<MissingCall>,
    /// Scripts listed in the manifest that could not be read.
    pub unreadable: Vec<String>,
    /// Set when the resource could not be analysed at all.
    pub error: Option<String>,
}

impl ResourceCompat {
    /// Share of called names that exist, `0..=100` (100 when nothing is called).
    pub fn score(&self) -> u32 {
        if self.called == 0 {
            return 100;
        }
        u32::try_from(self.known * 100 / self.called).unwrap_or(100)
    }

    /// Names that are missing (not mapped and no raw native either).
    pub fn missing_count(&self) -> usize {
        self.called - self.known - self.raw
    }

    /// The report as a JSON object (full lists, no cut).
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "resource": self.name,
            "error": self.error,
            "called": self.called,
            "mapped": self.known,
            "raw": self.raw,
            "missing": self.missing_count(),
            "score": self.score(),
            "unreadable": self.unreadable,
            "not_mapped": self.missing.iter().map(|m| serde_json::json!({
                "name": m.name, "side": m.side, "calls": m.calls, "raw": m.raw,
            })).collect::<Vec<_>>(),
            "calls": self.names.iter().map(|c| serde_json::json!([c.name, c.side, c.calls])).collect::<Vec<_>>(),
        })
    }
}

/// Lua source with comments and string contents blanked (kept the same length), so a scan
/// only sees code.
fn strip_lua(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = b.to_vec();
    let mut i = 0;
    let blank = |out: &mut Vec<u8>, from: usize, to: usize| {
        for c in &mut out[from..to.min(b.len())] {
            if *c != b'\n' {
                *c = b' ';
            }
        }
    };
    // `[[`, `[=[`... long bracket at `i`: returns the level.
    let long_open = |i: usize| -> Option<usize> {
        if b.get(i) != Some(&b'[') {
            return None;
        }
        let mut j = i + 1;
        while b.get(j) == Some(&b'=') {
            j += 1;
        }
        (b.get(j) == Some(&b'[')).then_some(j - i - 1)
    };
    let long_end = |from: usize, level: usize| -> usize {
        let close = format!("]{}]", "=".repeat(level));
        src[from..]
            .find(&close)
            .map_or(b.len(), |p| from + p + close.len())
    };
    while i < b.len() {
        if b[i] == b'-' && b.get(i + 1) == Some(&b'-') {
            let end = if let Some(level) = long_open(i + 2) {
                long_end(i + 2, level)
            } else {
                src[i..].find('\n').map_or(b.len(), |p| i + p)
            };
            blank(&mut out, i, end);
            i = end;
        } else if let Some(level) = long_open(i) {
            let end = long_end(i, level);
            blank(&mut out, i, end);
            i = end;
        } else if b[i] == b'"' || b[i] == b'\'' {
            let q = b[i];
            let mut j = i + 1;
            while j < b.len() && b[j] != q && b[j] != b'\n' {
                if b[j] == b'\\' {
                    j += 1;
                }
                j += 1;
            }
            let end = (j + 1).min(b.len());
            blank(&mut out, i + 1, end.saturating_sub(1).max(i + 1));
            i = end;
        } else {
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_default()
}

fn is_ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_'
}

fn is_ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// The `PascalCase` global calls in `src` (`Name(`, `Name "x"`, `Name {..}`, `Tbl.Name(`) with
/// their counts, and the names `src` defines itself (functions and assigned globals).
pub fn scan_lua(src: &str) -> (BTreeMap<String, u32>, BTreeSet<String>) {
    let code = strip_lua(src);
    let b = code.as_bytes();
    let mut calls = BTreeMap::new();
    let mut defined = BTreeSet::new();
    let mut i = 0;
    while i < b.len() {
        if !is_ident_start(b[i]) || (i > 0 && is_ident(b[i - 1])) {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && is_ident(b[i]) {
            i += 1;
        }
        // A dotted path `A.B` (no `:` method calls).
        let mut end = i;
        while end + 1 < b.len() && b[end] == b'.' && is_ident_start(b[end + 1]) {
            end += 1;
            while end < b.len() && is_ident(b[end]) {
                end += 1;
            }
        }
        let path = &code[start..end];
        let prev = code[..start].trim_end();
        let after_field = prev.ends_with('.') || prev.ends_with(':');
        let mut k = end;
        while k < b.len() && b[k].is_ascii_whitespace() && b[k] != b'\n' {
            k += 1;
        }
        let next = b.get(k).copied();
        let head = path.split('.').next().unwrap_or("");
        if !after_field && head.as_bytes()[0].is_ascii_uppercase() {
            let assigned = next == Some(b'=') && b.get(k + 1) != Some(&b'=') && !path.contains('.');
            if prev.ends_with("function") || assigned {
                defined.insert(path.to_owned());
            } else if matches!(next, Some(b'(' | b'"' | b'\'' | b'{'))
                && path.split('.').count() <= 2
            {
                *calls.entry(path.to_owned()).or_insert(0) += 1;
            }
        }
        i = end.max(start + 1);
    }
    (calls, defined)
}

/// Writes the probe resource (the compat layer's scripts, when `compat_dir` is given, plus a
/// script exporting the VM's global functions) into `dir`.
fn write_probe(dir: &Path, compat_dir: Option<&Path>) -> Result<(), String> {
    let io = |e: std::io::Error| format!("probe: {e}");
    fs::create_dir_all(dir).map_err(io)?;
    let mut shared = Vec::new();
    let mut server = Vec::new();
    let mut client = Vec::new();
    if let Some(c) = compat_dir {
        for (side, files, list) in [
            ("shared", &["compat.lua"][..], &mut shared),
            ("server", &["compat.lua", "install.lua"][..], &mut server),
            ("client", &["compat.lua", "install.lua"][..], &mut client),
        ] {
            fs::create_dir_all(dir.join(side)).map_err(io)?;
            for f in files {
                fs::copy(c.join(side).join(f), dir.join(side).join(f)).map_err(io)?;
                list.push(format!("\"{side}/{f}\""));
            }
        }
    }
    fs::write(
        dir.join("probe.lua"),
        r#"exports("ProbeNames", function()
    local out = {}
    for k, v in pairs(_G) do
        if type(k) == "string" then
            if type(v) == "function" then
                out[#out + 1] = k
            elseif type(v) == "table" and k ~= "_G" and k:match("^%u") then
                for k2, v2 in pairs(v) do
                    if type(k2) == "string" and type(v2) == "function" then
                        out[#out + 1] = k .. "." .. k2
                    end
                end
            end
        end
    end
    return table.concat(out, "\n")
end)
"#,
    )
    .map_err(io)?;
    // Listed once (shared): it reads the globals when called, after every script has run.
    shared.push("\"probe.lua\"".to_owned());
    let export = r#"{ name = "ProbeNames", params = [], returns = "string", description = "Global function names." }"#;
    let toml = format!(
        "[resource]\napi_version = 2\nname = \"{PROBE_RESOURCE}\"\nversion = \"0.1.0\"\nauthor = \"americasm-cli\"\ndescription = \"Lists the VM's global functions.\"\ndependencies = []\n\n[scripts]\nshared = [{}]\nserver = [{}]\nclient = [{}]\n\n[exports]\nserver = [{export}]\nclient = [{export}]\n",
        shared.join(", "),
        server.join(", "),
        client.join(", "),
    );
    fs::write(dir.join("resource.toml"), toml).map_err(io)
}

fn probe_side(bundle: &ResourceBundle, side: ScriptSide) -> Result<BTreeSet<String>, String> {
    let host = InMemoryHostApi::new();
    host.register_resource_capabilities(
        bundle.name(),
        bundle.manifest.resource.api_version,
        bundle.manifest.capabilities,
    );
    let mut rt = LuaScriptRuntime::new(
        side,
        LuaSandboxConfig {
            hard_budget_us: 2_000_000,
            ..LuaSandboxConfig::default()
        },
    );
    rt.load_resource(bundle, &host)
        .map_err(|e| format!("probe load: {e}"))?;
    match rt
        .call_export(PROBE_RESOURCE, "ProbeNames", vec![], &host)
        .map_err(|e| format!("probe call: {e}"))?
    {
        ScriptValue::Str(s) => Ok(s.lines().map(str::to_owned).collect()),
        other => Err(format!("probe returned {other:?}")),
    }
}

/// The global functions client and server Lua VMs offer, probed from real runtimes, with the
/// compat layer loaded when `compat_dir` is given.
pub fn probe_known_globals(compat_dir: Option<&Path>) -> Result<KnownGlobals, String> {
    let dir = std::env::temp_dir().join(format!("{PROBE_RESOURCE}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let result = write_probe(&dir, compat_dir).and_then(|()| {
        let bundle = ResourceBundle::load_from_dir(&dir).map_err(|e| format!("probe: {e}"))?;
        Ok(KnownGlobals {
            client: probe_side(&bundle, ScriptSide::Client)?,
            server: probe_side(&bundle, ScriptSide::Server)?,
            with_compat: compat_dir.is_some(),
            import_roots: compat_dir
                .and_then(Path::parent)
                .map(Path::to_path_buf)
                .into_iter()
                .collect(),
            raw_client: compat_dir.map(load_named_natives).unwrap_or_default(),
        })
    });
    let _ = fs::remove_dir_all(&dir);
    result
}

/// Finds the compat layer folder: `explicit`, else the compat layer folder next to or above
/// `near` (a resources folder holds it), else in the current directory's `resources/`.
pub fn find_compat_dir(explicit: Option<&Path>, near: &Path) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return p.join("resource.toml").is_file().then(|| p.to_path_buf());
    }
    let mut cur = Some(near);
    while let Some(d) = cur {
        for cand in [
            d.join(COMPAT_RESOURCE),
            d.join("resources").join(COMPAT_RESOURCE),
        ] {
            if cand.join("resource.toml").is_file() {
                return Some(cand);
            }
        }
        cur = d.parent();
    }
    None
}

fn manifest_of(dir: &Path, name: &str) -> Result<ResourceManifest, String> {
    let toml = dir.join("resource.toml");
    if toml.is_file() {
        ResourceManifest::load(&toml).map_err(|e| e.to_string())
    } else {
        convert_fxmanifest_dir(dir, name)
            .map(|c| c.manifest)
            .map_err(|e| e.to_string())
    }
}

/// Analyses one resource folder against `known`.
pub fn analyse_resource(dir: &Path, known: &KnownGlobals) -> ResourceCompat {
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut out = ResourceCompat {
        name: name.clone(),
        dir: dir.to_path_buf(),
        called: 0,
        known: 0,
        raw: 0,
        names: Vec::new(),
        missing: Vec::new(),
        unreadable: Vec::new(),
        error: None,
    };
    let manifest = match manifest_of(dir, &name) {
        Ok(m) => m,
        Err(e) => {
            out.error = Some(e);
            return out;
        }
    };
    // name -> (calls, from client, from server)
    let mut called: BTreeMap<String, (u32, bool, bool)> = BTreeMap::new();
    let mut defined = BTreeSet::new();
    let sides = [
        (&manifest.scripts.shared, true, true),
        (&manifest.scripts.client, true, false),
        (&manifest.scripts.server, false, true),
    ];
    for (files, on_client, on_server) in sides {
        for rel in files {
            if rel.starts_with('@') || !rel.to_ascii_lowercase().ends_with(".lua") {
                continue;
            }
            let path = dir.join(rel);
            let text = fs::metadata(&path)
                .ok()
                .filter(|m| m.is_file() && m.len() <= MAX_SCRIPT_BYTES)
                .and_then(|_| fs::read(&path).ok())
                .map(|b| String::from_utf8_lossy(&b).into_owned());
            let Some(text) = text else {
                out.unreadable.push(rel.clone());
                continue;
            };
            let (calls, defs) = scan_lua(&text);
            defined.extend(defs);
            for (n, c) in calls {
                let e = called.entry(n).or_insert((0, false, false));
                e.0 += c;
                e.1 |= on_client;
                e.2 |= on_server;
            }
        }
    }
    // `@resource/file` imports (americasm-mysql's `MySQL`...) define names too.
    let roots: Vec<PathBuf> = dir
        .parent()
        .map(Path::to_path_buf)
        .into_iter()
        .chain(known.import_roots.iter().cloned())
        .collect();
    for imp in manifest
        .imports
        .shared
        .iter()
        .chain(&manifest.imports.client)
        .chain(&manifest.imports.server)
    {
        let Some((res, rel)) = imp.strip_prefix('@').and_then(|s| s.split_once('/')) else {
            continue;
        };
        if res == COMPAT_RESOURCE || rel.contains("..") {
            continue;
        }
        if let Some(text) = roots
            .iter()
            .find_map(|r| fs::read_to_string(r.join(res).join(rel)).ok())
        {
            defined.extend(scan_lua(&text).1);
        }
    }
    for (n, (calls, on_client, on_server)) in called {
        let head = n.split('.').next().unwrap_or("");
        if defined.contains(&n) || defined.contains(head) {
            continue;
        }
        let c = CalledName {
            name: n,
            side: match (on_client, on_server) {
                (true, true) => "client+server",
                (true, false) => "client",
                _ => "server",
            },
            calls,
        };
        out.called += 1;
        match c.state(known) {
            CallState::Mapped => out.known += 1,
            state => {
                let on_c = c.side != "server";
                let on_s = c.side != "client";
                let miss_client = on_c && !known.client.contains(&c.name);
                let miss_server = on_s && !known.server.contains(&c.name);
                if state == CallState::Raw {
                    out.raw += 1;
                }
                out.missing.push(MissingCall {
                    name: c.name.clone(),
                    side: match (miss_client, miss_server) {
                        (true, true) => "client+server",
                        (true, false) => "client",
                        _ => "server",
                    },
                    calls: c.calls,
                    raw: state == CallState::Raw,
                });
            }
        }
        out.names.push(c);
    }
    out.missing
        .sort_by(|a, b| b.calls.cmp(&a.calls).then_with(|| a.name.cmp(&b.name)));
    out
}

/// One resource of the corpus: where it came from and the names it calls (derived data only,
/// no third-party code).
#[derive(Clone, Debug)]
pub struct CorpusResource {
    pub repo: String,
    pub commit: String,
    pub resource: String,
    pub names: Vec<CalledName>,
}

/// The FiveM corpus fixture (`tests/fixtures/fivem-corpus.json`, refreshed by
/// `tools/compat-corpus.sh`).
#[derive(Clone, Debug)]
pub struct CorpusFixture {
    /// Mapped share (per mille) the runtime must keep.
    pub baseline_permille: u32,
    pub resources: Vec<CorpusResource>,
}

/// Mapped, raw and total called names over a whole corpus.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CorpusScore {
    pub mapped: usize,
    pub raw: usize,
    pub total: usize,
}

impl CorpusScore {
    /// Mapped share in per mille (1000 when nothing is called).
    pub fn mapped_permille(&self) -> u32 {
        if self.total == 0 {
            return 1000;
        }
        u32::try_from(self.mapped * 1000 / self.total).unwrap_or(1000)
    }
}

fn side_str(s: &str) -> Option<&'static str> {
    match s {
        "client" => Some("client"),
        "server" => Some("server"),
        "client+server" => Some("client+server"),
        _ => None,
    }
}

impl CorpusFixture {
    /// Parses the fixture JSON.
    pub fn parse(text: &str) -> Result<Self, String> {
        let v: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let baseline_permille = v["baseline_mapped_permille"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or("baseline_mapped_permille missing")?;
        let mut resources = Vec::new();
        for r in v["resources"].as_array().ok_or("resources missing")? {
            let text_of = |k: &str| r[k].as_str().unwrap_or_default().to_owned();
            let mut names = Vec::new();
            for c in r["calls"].as_array().ok_or("calls missing")? {
                let name = c[0].as_str().ok_or("call name")?.to_owned();
                let side = c[1].as_str().and_then(side_str).ok_or("call side")?;
                let calls = c[2]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or("call count")?;
                names.push(CalledName { name, side, calls });
            }
            resources.push(CorpusResource {
                repo: text_of("repo"),
                commit: text_of("commit"),
                resource: text_of("resource"),
                names,
            });
        }
        Ok(Self {
            baseline_permille,
            resources,
        })
    }

    /// Scores the corpus against `known`.
    pub fn score(&self, known: &KnownGlobals) -> CorpusScore {
        let mut s = CorpusScore::default();
        for c in self.resources.iter().flat_map(|r| &r.names) {
            s.total += 1;
            match c.state(known) {
                CallState::Mapped => s.mapped += 1,
                CallState::Raw => s.raw += 1,
                CallState::Missing => {}
            }
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_finds_global_calls_and_skips_comments_strings_methods_and_own_functions() {
        let src = r#"
-- GetPlayerPed(-1) in a comment
--[[ TriggerEvent('x') in a block comment ]]
local function helper() return GetEntityCoords(PlayerPedId()) end
function MyThing(a) return a end
Config = {}
CreateThread(function()
    while true do
        Utils.Wait(0)
        DrawText3D(1, 2, 3, "SetEntityHealth(ped, 0) in a string")
        local s = ("x"):Format(1)
        obj:Method(2)
        MyThing(1)
        print(json.encode({}))
        TriggerServerEvent 'a:b'
    end
end)
"#;
        let (calls, defined) = scan_lua(src);
        let names: Vec<&str> = calls.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            [
                "CreateThread",
                "DrawText3D",
                "GetEntityCoords",
                "MyThing",
                "PlayerPedId",
                "TriggerServerEvent",
                "Utils.Wait"
            ]
        );
        assert!(defined.contains("MyThing") && defined.contains("Config"));
        assert!(!calls.contains_key("SetEntityHealth"));
        assert!(!calls.contains_key("Format") && !calls.contains_key("Method"));
    }

    #[test]
    fn long_strings_and_escaped_quotes_are_blanked() {
        let src = "local a = [==[ GetX() ]==] local b = \"q\\\" GetY()\" GetZ()";
        let (calls, _) = scan_lua(src);
        assert_eq!(calls.keys().collect::<Vec<_>>(), ["GetZ"]);
    }

    fn compat_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../resources")
            .join(COMPAT_RESOURCE)
    }

    #[test]
    fn probe_lists_runtime_and_compat_globals_per_side() {
        let known = probe_known_globals(Some(&compat_dir())).expect("probe");
        assert!(known.with_compat);
        for side in [&known.client, &known.server] {
            assert!(side.contains("TriggerEvent"), "runtime global");
            assert!(side.iter().any(|n| n.contains('.')), "table functions");
        }
        assert!(known.client.contains("TriggerServerEvent"));
        assert!(
            known.client.contains("PlayerPedId"),
            "compat global on the client"
        );
        assert!(!known.client.contains("ProbeNames"));
    }

    #[test]
    fn a_resource_is_scored_against_the_side_it_runs_on() {
        let dir = std::env::temp_dir().join(format!("amcli-compat-report-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("client")).unwrap();
        fs::write(
            dir.join("fxmanifest.lua"),
            "fx_version 'cerulean'\ngame 'gta5'\nclient_script 'client/main.lua'\n",
        )
        .unwrap();
        fs::write(
            dir.join("client/main.lua"),
            "CreateThread(function() local p = PlayerPedId() SetPedToRagdoll(p, 1, 1, 0) SetPedToRagdoll(p, 1, 1, 0) end)\n",
        )
        .unwrap();
        let known = KnownGlobals {
            client: ["CreateThread", "PlayerPedId"].map(str::to_owned).into(),
            server: BTreeSet::new(),
            with_compat: true,
            import_roots: Vec::new(),
            raw_client: ["SetPedToRagdoll".to_owned()].into(),
        };
        let r = analyse_resource(&dir, &known);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(r.error, None);
        assert_eq!((r.called, r.known, r.raw, r.missing_count()), (3, 2, 1, 0));
        assert_eq!(r.score(), 66);
        assert_eq!(
            r.missing,
            [MissingCall {
                name: "SetPedToRagdoll".to_owned(),
                side: "client",
                calls: 2,
                raw: true,
            }]
        );
    }

    #[test]
    fn named_natives_are_read_from_the_compat_layer() {
        let raw = load_named_natives(&compat_dir());
        assert!(raw.len() > 1000, "{}", raw.len());
        assert!(raw.contains("FreezeEntityPosition"));
    }

    #[test]
    fn a_name_missing_on_the_server_is_never_raw() {
        let known = KnownGlobals {
            client: BTreeSet::new(),
            server: BTreeSet::new(),
            with_compat: true,
            import_roots: Vec::new(),
            raw_client: ["X".to_owned()].into(),
        };
        let call = |side| CalledName {
            name: "X".to_owned(),
            side,
            calls: 1,
        };
        assert_eq!(call("client").state(&known), CallState::Raw);
        assert_eq!(call("client+server").state(&known), CallState::Missing);
        assert_eq!(call("server").state(&known), CallState::Missing);
    }

    /// The popular FiveM resources in the corpus fixture must not lose mapped natives. Raise
    /// `baseline_mapped_permille` in the fixture when a change maps more.
    #[test]
    fn corpus_score_does_not_go_down() {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fivem-corpus.json");
        let fixture = CorpusFixture::parse(&fs::read_to_string(path).expect("fixture"))
            .expect("parse fixture");
        assert!(fixture.resources.len() >= 40);
        let known = probe_known_globals(Some(&compat_dir())).expect("probe");
        let score = fixture.score(&known);
        eprintln!(
            "corpus: {} mapped, {} raw, {} total ({} per mille mapped, baseline {})",
            score.mapped,
            score.raw,
            score.total,
            score.mapped_permille(),
            fixture.baseline_permille
        );
        assert!(
            score.mapped_permille() >= fixture.baseline_permille,
            "FiveM corpus score went down: {} per mille mapped, baseline {}",
            score.mapped_permille(),
            fixture.baseline_permille
        );
    }

    /// Lists the missing names used by the most corpus resources:
    /// `cargo test -p americasm-cli corpus_missing_top -- --ignored --nocapture`.
    #[test]
    #[ignore = "report, not a check"]
    fn corpus_missing_top() {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fivem-corpus.json");
        let fixture = CorpusFixture::parse(&fs::read_to_string(path).expect("fixture"))
            .expect("parse fixture");
        let known = probe_known_globals(Some(&compat_dir())).expect("probe");
        let mut missing: BTreeMap<(String, &str), (u32, u32)> = BTreeMap::new();
        for c in fixture.resources.iter().flat_map(|r| &r.names) {
            if c.state(&known) == CallState::Missing {
                let e = missing.entry((c.name.clone(), c.side)).or_default();
                e.0 += 1;
                e.1 += c.calls;
            }
        }
        let mut rows: Vec<_> = missing.into_iter().collect();
        rows.sort_by_key(|r| std::cmp::Reverse(r.1));
        for ((name, side), (resources, calls)) in rows.iter().take(150) {
            eprintln!("{resources:3} res {calls:5} calls  {side:13} {name}");
        }
    }
}
