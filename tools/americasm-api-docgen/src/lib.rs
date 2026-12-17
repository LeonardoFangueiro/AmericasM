//! Generates Markdown API reference (`AMERICASM_LUA_API.md`), LuaLS `---@meta`
//! type stubs (`americasm_natives.lua`), and TypeScript ambient declarations (`americasm.d.ts`)
//! and a machine-readable reference (`americasm-api.json`)
//! directly from `americasm_scripting::BUILTIN_API_DOCS` and `[exports]` declarations
//! scanned from `resources/*/resource.toml`.
//!
//! Legacy compatibility aliases (`CTA_LUA_API.md` and `cta_natives.lua`) are emitted
//! alongside the canonical V2.0 outputs so existing tooling keeps working seamlessly.

#![forbid(unsafe_code)]

pub mod html_site;
pub use html_site::{HtmlSiteConfig, HtmlSiteReport, generate_html_site, markdown_to_html};

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use americasm_resources::{ExportSignatureDoc, ResourceManifest};
use americasm_scripting::ts_types::{
    Dialect, format_ts_api_params, format_ts_export_params, lua_return_to_ts, sanitize_jsdoc,
};
use americasm_scripting::{ApiDocEntry, BUILTIN_API_DOCS};

mod csharp;
pub use csharp::render_csharp;
pub mod events;
pub mod json_api;
pub mod shapes;
pub mod named_natives;
pub mod ts_for_lua;

/// Typed `[exports]` metadata extracted from a single `resource.toml` manifest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResourceExportsEntry {
    pub resource: String,
    pub version: String,
    pub description: String,
    pub server: Vec<ExportSignatureDoc>,
    pub client: Vec<ExportSignatureDoc>,
}

/// Summary returned after writing documentation artifacts to disk.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DocgenReport {
    pub binding_count: usize,
    pub named_native_count: usize,
    pub event_count: usize,
    pub resource_count: usize,
    pub export_count: usize,
    pub written_files: Vec<PathBuf>,
}

/// Scans immediate child directories under `resources_dir` for `resource.toml` files
/// declaring `[exports]` entries. Returns entries sorted deterministically by resource name.
pub fn scan_resource_exports(resources_dir: &Path) -> io::Result<Vec<ResourceExportsEntry>> {
    if !resources_dir.exists() {
        return Ok(Vec::new());
    }
    let mut results = Vec::new();
    for entry in fs::read_dir(resources_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let manifest_path = path.join("resource.toml");
        if !manifest_path.is_file() {
            continue;
        }
        let manifest = ResourceManifest::load(&manifest_path).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("failed to parse {}: {err}", manifest_path.display()),
            )
        })?;
        if manifest.exports.server.is_empty() && manifest.exports.client.is_empty() {
            continue;
        }
        results.push(ResourceExportsEntry {
            resource: manifest.resource.name,
            version: manifest.resource.version,
            description: manifest.resource.description,
            server: manifest.exports.server,
            client: manifest.exports.client,
        });
    }
    results.sort_by(|a, b| a.resource.cmp(&b.resource));
    Ok(results)
}

/// Folder for the type files of TypeScript that compiles to Lua, inside the output folder.
pub const TYPESCRIPT_DIR: &str = "typescript";

/// Generates and writes `AMERICASM_LUA_API.md`, `americasm_natives.lua`, `americasm.d.ts`, `API.g.cs`,
/// and legacy `CTA_LUA_API.md` / `cta_natives.lua` compatibility files into `out_dir`.
pub fn generate_docs(out_dir: &Path, resources_dir: Option<&Path>) -> io::Result<DocgenReport> {
    fs::create_dir_all(out_dir)?;
    let resource_exports = match resources_dir {
        Some(dir) => scan_resource_exports(dir)?,
        None => Vec::new(),
    };
    let md = render_markdown_with_exports(BUILTIN_API_DOCS, &resource_exports);
    let lua_meta = render_luals_meta_with_exports(BUILTIN_API_DOCS, &resource_exports);
    let ts_dts = render_typescript_dts_with_exports(BUILTIN_API_DOCS, &resource_exports);
    let cs = render_csharp(BUILTIN_API_DOCS);
    let named = match resources_dir {
        Some(dir) => {
            let path = dir.join(named_natives::NAMED_NATIVES_FILE);
            match fs::read_to_string(&path) {
                Ok(text) => named_natives::parse_named_natives(&text),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
                Err(e) => return Err(e),
            }
        }
        None => Vec::new(),
    };
    let named_lua = named_natives::render_named_natives_luals(&named);
    let api_json = json_api::render_json(
        env!("CARGO_PKG_VERSION"),
        BUILTIN_API_DOCS,
        events::BUILTIN_EVENTS,
        &resource_exports,
        &named,
    );

    let mut files = vec![
        ("AMERICASM_LUA_API.md", md.as_str()),
        ("americasm_natives.lua", lua_meta.as_str()),
        ("americasm.d.ts", ts_dts.as_str()),
        ("API.g.cs", cs.as_str()),
        (json_api::JSON_FILE, api_json.as_str()),
        ("CTA_LUA_API.md", md.as_str()),
        ("cta_natives.lua", lua_meta.as_str()),
    ];
    if !named.is_empty() {
        files.push(("americasm_named_natives.lua", named_lua.as_str()));
    }
    // Minified copies for americasm.tech/api/v1/ (not committed; the release deploys them).
    let published = json_api::publish_files(&api_json);
    for (name, body) in &published {
        files.push((*name, body.as_str()));
    }
    let mut written_files = Vec::with_capacity(files.len());
    let ts_dir = out_dir.join(TYPESCRIPT_DIR);
    fs::create_dir_all(&ts_dir)?;
    for (filename, content) in ts_for_lua::render(BUILTIN_API_DOCS, &named) {
        let path = ts_dir.join(filename);
        fs::write(&path, content)?;
        written_files.push(path);
    }
    for (filename, content) in files {
        let path = out_dir.join(filename);
        fs::write(&path, content)?;
        written_files.push(path);
    }

    let export_count = resource_exports
        .iter()
        .map(|r| r.server.len() + r.client.len())
        .sum();
    Ok(DocgenReport {
        binding_count: BUILTIN_API_DOCS.len(),
        named_native_count: named.len(),
        event_count: events::BUILTIN_EVENTS.len(),
        resource_count: resource_exports.len(),
        export_count,
        written_files,
    })
}

/// Renders a categorized Markdown API reference from the canonical Rust binding table.
pub fn render_markdown(entries: &[ApiDocEntry]) -> String {
    render_markdown_with_exports(entries, &[])
}

/// Renders a categorized Markdown API reference including scanned resource `[exports]`.
pub fn render_markdown_with_exports(
    entries: &[ApiDocEntry],
    resource_exports: &[ResourceExportsEntry],
) -> String {
    let mut by_cat: BTreeMap<&str, Vec<&ApiDocEntry>> = BTreeMap::new();
    for entry in entries {
        by_cat.entry(entry.category).or_default().push(entry);
    }

    let mut out = String::from(
        "# AmericasM Lua 5.4 Scripting API Reference\n\n\
         > Auto-generated by `americasm-api-docgen` directly from `americasm_scripting::BUILTIN_API_DOCS` and `resources/*/resource.toml` `[exports]`.\n\n",
    );

    for (cat, list) in by_cat {
        out.push_str(&format!("## {cat}\n\n"));
        for e in list {
            let sig_args = e
                .params
                .iter()
                .map(|p| format!("{}: {}", p.name, p.lua_type))
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!(
                "### `{}({}) -> {}` (`{}`)\n\n{}\n\n",
                e.name, sig_args, e.returns, e.side, e.summary
            ));
            if !e.params.is_empty() {
                out.push_str("| Parameter | Type | Description |\n|---|---|---|\n");
                for p in e.params {
                    out.push_str(&format!(
                        "| `{}` | `{}` | {} |\n",
                        p.name, p.lua_type, p.description
                    ));
                }
                out.push('\n');
            }
            out.push_str(&format!("```lua\n{}\n```\n\n", e.example));
        }
    }

    if !resource_exports.is_empty() {
        out.push_str("## Resource Exports\n\n");
        for res in resource_exports {
            out.push_str(&format!("### `{}` (`v{}`)\n\n", res.resource, res.version));
            if !res.description.is_empty() {
                out.push_str(&format!("{}\n\n", res.description));
            }
            render_export_table(&mut out, "Server Exports", &res.resource, &res.server);
            render_export_table(&mut out, "Client Exports", &res.resource, &res.client);
        }
    }

    out
}

fn render_export_table(
    out: &mut String,
    heading: &str,
    resource: &str,
    exports: &[ExportSignatureDoc],
) {
    if exports.is_empty() {
        return;
    }
    out.push_str(&format!("#### {heading}\n\n"));
    out.push_str("| Export | Signature | Returns | Description |\n|---|---|---|---|\n");
    for exp in exports {
        let params = exp.params.join(", ");
        let ret = if exp.returns.is_empty() {
            "any"
        } else {
            exp.returns.as_str()
        };
        // A bare `|` would end the table cell.
        let desc = if exp.description.is_empty() {
            "-".to_owned()
        } else {
            exp.description.replace('|', "\\|")
        };
        out.push_str(&format!(
            "| `exports[\"{resource}\"].{}` | `({})` | `{ret}` | {desc} |\n",
            exp.name, params
        ));
    }
    out.push('\n');
}

/// Renders a LuaLS (`---@meta`) stub file (`americasm_natives.lua`) for full IDE autocomplete.
pub fn render_luals_meta(entries: &[ApiDocEntry]) -> String {
    render_luals_meta_with_exports(entries, &[])
}

/// Renders a LuaLS (`---@meta`) stub file including typed `[exports]` classes from scanned resources.
pub fn render_luals_meta_with_exports(
    entries: &[ApiDocEntry],
    resource_exports: &[ResourceExportsEntry],
) -> String {
    let mut out = String::from(
        "---@meta\n\
         --- Auto-generated by `americasm-api-docgen` directly from `americasm_scripting::BUILTIN_API_DOCS`.\n\n\
         ---@class AmericasmStateBag\n\
         ---@field [string] any\n\
         ---@field set fun(self: AmericasmStateBag, key: string, value: any, replicated?: boolean)\n\n\
         ---@type AmericasmStateBag\n\
         GlobalState = {}\n\n\
         ---@type integer\n\
         source = 0\n\n\
         ---@class vector3\n\
         ---@field x number\n\
         ---@field y number\n\
         ---@field z number\n\n\
         ---@class AmericasmLibCallback\n\
         ---@field register fun(name: string, handler: fun(source: integer, ...: any): ...)\n\
         ---@field await fun(name: string, timeoutMs?: integer, ...: any): ...\n\
         ---@field trigger fun(name: string, callback: fun(...: any), ...: any)\n\n\
         ---@class AmericasmZoneHandle\n\
         ---@field id integer\n\
         ---@field kind \"sphere\"|\"box\"|\"poly\"\n\
         ---@field contains fun(self: AmericasmZoneHandle, x: number, y: number, z: number): boolean\n\
         ---@field remove fun(self: AmericasmZoneHandle)\n\n\
         ---@class AmericasmLibZones\n\
         ---@field sphere fun(opts: table): AmericasmZoneHandle\n\
         ---@field box fun(opts: table): AmericasmZoneHandle\n\
         ---@field poly fun(opts: table): AmericasmZoneHandle\n\
         ---@field remove fun(idOrZone: integer|AmericasmZoneHandle)\n\
         ---@field tick fun(x?: number, y?: number, z?: number): integer\n\
         ---@field count fun(): integer\n\n\
         ---@class AmericasmLibTarget\n\
         ---@field addSphereZone fun(opts: table): integer\n\
         ---@field addBoxZone fun(opts: table): integer\n\
         ---@field addLocalPoint fun(opts: table): integer\n\
         ---@field removeZone fun(id: integer): boolean\n\
         ---@field step fun(px?: number, py?: number, pz?: number): table?, number?, table?\n\
         ---@field getZones fun(): table<integer, table>\n\
         ---@field clear fun()\n\n\
         ---@class AmericasmLib\n\
         ---@field version string\n\
         ---@field callback AmericasmLibCallback\n\
         ---@field zones AmericasmLibZones\n\
         ---@field target AmericasmLibTarget\n\
         ---@field math table<string, fun(...: any): any>\n\
         ---@field table table<string, fun(...: any): any>\n\
         ---@field cache table<string, any>\n\
         ---@field notify fun(optsOrText: string|table, target?: integer): boolean\n\
         ---@field showTextUI fun(text: string, opts?: table): boolean\n\
         ---@field hideTextUI fun(): boolean\n\
         ---@field isTextUIOpen fun(): boolean, string?\n\
         ---@field registerContext fun(ctx: table): boolean\n\
         ---@field showContext fun(id: string): boolean\n\
         ---@field hideContext fun(invokeExit?: boolean): boolean\n\
         ---@field getOpenContextMenu fun(): string?\n\
         ---@field progressBar fun(opts: table): integer\n\
         ---@field progressActive fun(): boolean\n\
         ---@field cancelProgress fun(): boolean\n\
         ---@field skillCheck fun(difficulty: string|table, inputs?: table|fun(passed: boolean), cb?: fun(passed: boolean)): integer\n\
         ---@field skillCheckActive fun(): boolean\n\
         ---@field cancelSkillCheck fun(): boolean\n\
         ---@field inputDialog fun(heading: string, rows: table[], optsOrCb?: table|fun(values: any[]?)): integer\n\
         ---@field closeInputDialog fun(): boolean\n\
         ---@field blips table<string, fun(...: any): any>\n\
         ---@field markers table<string, fun(...: any): any>\n\n\
         ---@type AmericasmLib\n\
         lib = {}\n\n",
    );

    if resource_exports.is_empty() {
        out.push_str(
            "---@type table<string, table<string, fun(...: any): any>> | fun(name: string, fn: fun(...: any): any)\n\
             exports = {}\n\n",
        );
    } else {
        for res in resource_exports {
            let class_name = format!("AmericasmExports_{}", sanitize_lua_ident(&res.resource));
            out.push_str(&format!("---@class {class_name}\n"));
            let mut seen = BTreeMap::new();
            for exp in res.server.iter().chain(res.client.iter()) {
                seen.entry(exp.name.as_str()).or_insert(exp);
            }
            for (_, exp) in seen {
                let fn_sig = format_lua_export_fn(exp);
                if exp.description.is_empty() {
                    out.push_str(&format!("---@field {} {fn_sig}\n", exp.name));
                } else {
                    out.push_str(&format!(
                        "---@field {} {fn_sig} {}\n",
                        exp.name, exp.description
                    ));
                }
            }
            out.push('\n');
        }

        out.push_str("---@class AmericasmExportsTable\n");
        for res in resource_exports {
            let class_name = format!("AmericasmExports_{}", sanitize_lua_ident(&res.resource));
            out.push_str(&format!("---@field [\"{}\"] {class_name}\n", res.resource));
        }
        out.push_str("---@field [string] table<string, fun(...: any): any>\n");
        out.push_str(
            "---@type AmericasmExportsTable | fun(name: string, fn: fun(...: any): any)\n\
             exports = {}\n\n",
        );
    }

    for e in entries {
        out.push_str(&format!("--- [{}] {}\n", e.side, e.summary));
        let mut arg_names = Vec::new();
        for p in e.params {
            let clean_name = p.name.trim_end_matches('?');
            if clean_name == "..." {
                out.push_str(&format!("---@param ... {} {}\n", p.lua_type, p.description));
                arg_names.push("...");
            } else {
                // One doc row may name several numbers ("x1, y1, z1").
                for (name, clean) in p.name.split(',').zip(clean_name.split(',')) {
                    out.push_str(&format!(
                        "---@param {} {} {}\n",
                        name.trim(),
                        p.lua_type,
                        p.description
                    ));
                    arg_names.push(clean.trim());
                }
            }
        }
        if e.returns != "nil" {
            out.push_str(&format!("---@return {}\n", e.returns));
        }
        if e.name == "AddEventHandler" {
            out.push_str(&events::render_lua_overloads());
        }
        out.push_str(&format!(
            "function {}({}) end\n\n",
            e.name,
            arg_names.join(", ")
        ));
    }
    out.push_str(&events::render_lua_alias());
    out
}

fn sanitize_lua_ident(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

fn format_lua_export_fn(exp: &ExportSignatureDoc) -> String {
    let params = exp
        .params
        .iter()
        .map(|p| {
            let trimmed = p.trim();
            if trimmed.contains(':') {
                trimmed.to_owned()
            } else if trimmed == "..." {
                "...: any".to_owned()
            } else {
                format!("{trimmed}: any")
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let ret = if exp.returns.trim().is_empty() {
        "any"
    } else {
        exp.returns.trim()
    };
    format!("fun({params}): {ret}")
}

/// Renders TypeScript ambient declarations (`americasm.d.ts`) from the canonical Rust binding table.
pub fn render_typescript_dts(entries: &[ApiDocEntry]) -> String {
    render_typescript_dts_with_exports(entries, &[])
}

/// Renders TypeScript ambient declarations (`americasm.d.ts`) including typed `[exports]`
/// interfaces from scanned resources.
pub fn render_typescript_dts_with_exports(
    entries: &[ApiDocEntry],
    resource_exports: &[ResourceExportsEntry],
) -> String {
    let mut out = String::from(
        "/**\n\
         * AmericasM TypeScript Ambient Declarations (americasm.d.ts)\n\
         * Auto-generated by `americasm-api-docgen` directly from `americasm_scripting::BUILTIN_API_DOCS`\n\
         * and `resources/<name>/resource.toml` `[exports]`.\n\
         */\n\n\
         interface AmericasmStateBag {\n\
           [key: string]: any;\n\
           set(key: string, value: any, replicated?: boolean): void;\n\
         }\n\n\
         declare const GlobalState: AmericasmStateBag;\n\n\
         declare const source: number;\n\n\
         /** A position or direction: `{ x, y, z }`. */\n\
         interface vector3 {\n\
           x: number;\n\
           y: number;\n\
           z: number;\n\
         }\n\n\
         /** Prints to the server console (or the F8 console on clients). */\n\
         declare function print(...args: any[]): void;\n\n\
         interface AmericasmLibCallback {\n\
           register(name: string, handler: (source: number, ...args: any[]) => any): void;\n\
           await(name: string, timeoutMs?: number, ...args: any[]): any;\n\
           trigger(name: string, callback: (...args: any[]) => void, ...args: any[]): void;\n\
         }\n\n\
         interface AmericasmZoneHandle {\n\
           id: number;\n\
           kind: \"sphere\" | \"box\" | \"poly\";\n\
           contains(x: number, y: number, z: number): boolean;\n\
           remove(): void;\n\
         }\n\n\
         interface AmericasmLibZones {\n\
           sphere(opts: Record<string, any>): AmericasmZoneHandle;\n\
           box(opts: Record<string, any>): AmericasmZoneHandle;\n\
           poly(opts: Record<string, any>): AmericasmZoneHandle;\n\
           remove(idOrZone: number | AmericasmZoneHandle): void;\n\
           tick(x?: number, y?: number, z?: number): number;\n\
           count(): number;\n\
         }\n\n\
         interface AmericasmLibTarget {\n\
           addSphereZone(opts: Record<string, any>): number;\n\
           addBoxZone(opts: Record<string, any>): number;\n\
           addLocalPoint(opts: Record<string, any>): number;\n\
           removeZone(id: number): boolean;\n\
           step(px?: number, py?: number, pz?: number): [Record<string, any> | null, number | null, Record<string, any> | null];\n\
           getZones(): Record<number, Record<string, any>>;\n\
           clear(): void;\n\
         }\n\n\
         interface AmericasmLib {\n\
           version: string;\n\
           callback: AmericasmLibCallback;\n\
           zones: AmericasmLibZones;\n\
           target: AmericasmLibTarget;\n\
           math: Record<string, (...args: any[]) => any>;\n\
           table: Record<string, (...args: any[]) => any>;\n\
           cache: Record<string, any>;\n\
           notify(optsOrText: string | Record<string, any>, target?: number): boolean;\n\
           showTextUI(text: string, opts?: Record<string, any>): boolean;\n\
           hideTextUI(): boolean;\n\
           isTextUIOpen(): [boolean, string | null];\n\
           registerContext(ctx: Record<string, any>): boolean;\n\
           showContext(id: string): boolean;\n\
           hideContext(invokeExit?: boolean): boolean;\n\
           getOpenContextMenu(): string | null;\n\
           progressBar(opts: Record<string, any>): number;\n\
           progressActive(): boolean;\n\
           cancelProgress(): boolean;\n\
           skillCheck(difficulty: string | Record<string, any>, inputs?: Record<string, any> | ((passed: boolean) => void), cb?: (passed: boolean) => void): number;\n\
           skillCheckActive(): boolean;\n\
           cancelSkillCheck(): boolean;\n\
           inputDialog(heading: string, rows: Record<string, any>[], optsOrCb?: Record<string, any> | ((values: any[] | null) => void)): number;\n\
           closeInputDialog(): boolean;\n\
           blips: Record<string, (...args: any[]) => any>;\n\
           markers: Record<string, (...args: any[]) => any>;\n\
         }\n\n\
         declare const lib: AmericasmLib;\n\n",
    );

    if resource_exports.is_empty() {
        out.push_str(
            "interface AmericasmExportsTable {\n\
               (name: string, fn: (...args: any[]) => any): void;\n\
               /** JS runtime: register an export. */\n\
               register(name: string, fn: (...args: any[]) => any): void;\n\
               /** JS runtime: call another resource's export. */\n\
               call(resource: string, name: string, ...args: any[]): any;\n\
               [resourceName: string]: Record<string, (...args: any[]) => any>;\n\
             }\n\n\
             declare const exports: AmericasmExportsTable;\n\n",
        );
    } else {
        for res in resource_exports {
            let iface_name = format!("AmericasmExports_{}", sanitize_lua_ident(&res.resource));
            if !res.description.is_empty() {
                out.push_str(&format!(
                    "/** {} (v{}) */\n",
                    sanitize_jsdoc(&res.description),
                    res.version
                ));
            }
            out.push_str(&format!("interface {iface_name} {{\n"));
            let mut seen = BTreeMap::new();
            for exp in res.server.iter().chain(res.client.iter()) {
                seen.entry(exp.name.as_str()).or_insert(exp);
            }
            for (_, exp) in seen {
                if !exp.description.is_empty() {
                    out.push_str(&format!("  /** {} */\n", sanitize_jsdoc(&exp.description)));
                }
                let params_ts = format_ts_export_params(&exp.params, Dialect::Js);
                let ret_ts = if exp.returns.trim().is_empty() {
                    "any".to_owned()
                } else {
                    lua_return_to_ts(exp.returns.trim(), Dialect::Js)
                };
                out.push_str(&format!("  {}({params_ts}): {ret_ts};\n", exp.name));
            }
            out.push_str("}\n\n");
        }

        out.push_str("interface AmericasmExportsTable {\n");
        out.push_str("  (name: string, fn: (...args: any[]) => any): void;\n");
        out.push_str("  /** JS runtime: register an export. */\n");
        out.push_str("  register(name: string, fn: (...args: any[]) => any): void;\n");
        out.push_str("  /** JS runtime: call another resource's export. */\n");
        out.push_str("  call(resource: string, name: string, ...args: any[]): any;\n");
        for res in resource_exports {
            let iface_name = format!("AmericasmExports_{}", sanitize_lua_ident(&res.resource));
            out.push_str(&format!("  \"{}\": {iface_name};\n", res.resource));
        }
        out.push_str("  [resourceName: string]: any;\n");
        out.push_str("}\n\n");
        out.push_str("declare const exports: AmericasmExportsTable;\n\n");
    }

    for e in entries {
        out.push_str(&format!(
            "/**\n * [{}] {}\n",
            e.side,
            sanitize_jsdoc(e.summary)
        ));
        for p in e.params {
            let doc_name = if p.name == "..." {
                "args"
            } else {
                p.name.trim_end_matches('?')
            };
            out.push_str(&format!(
                " * @param {} {}\n",
                doc_name,
                sanitize_jsdoc(p.description)
            ));
        }
        out.push_str(" */\n");

        let ts_params = format_ts_api_params(e.params, Dialect::Js);
        let ts_ret = lua_return_to_ts(e.returns, Dialect::Js);
        out.push_str(&format!(
            "declare function {}({}): {};\n\n",
            e.name, ts_params, ts_ret
        ));
    }

    out.push_str(&events::render_ts());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_tmp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!("americasm_docgen_{tag}_{nanos}"))
    }

    #[test]
    fn generates_markdown_and_luals_meta_stubs() {
        let md = render_markdown(BUILTIN_API_DOCS);
        assert!(md.contains("# AmericasM Lua 5.4 Scripting API Reference"));
        assert!(md.contains("RegisterNetEvent"));
        assert!(md.contains("TriggerClientEvent"));
        assert!(md.contains("RegisterKeyMapping"));
        assert!(md.contains("GetPlayerHeading"));
        assert!(md.contains("GetPlayerHealth"));
        assert!(md.contains("IsPlayerInVehicle"));
        assert!(md.contains("GetCurrentShopZone"));
        assert!(md.contains("AddBlipForCoord"));
        assert!(md.contains("RemoveBlip"));
        assert!(md.contains("ShowNotification"));
        assert!(md.contains("ShowHelpText"));
        assert!(md.contains("SetPlayerRoutingBucket"));
        assert!(md.contains("GetPlayerRoutingBucket"));
        assert!(md.contains("SetEntityRoutingBucket"));
        // V2.0 additions
        assert!(md.contains("GetCurrentResourceName"));
        assert!(md.contains("IsPlayerAceAllowed"));
        assert!(md.contains("AddAce"));
        assert!(md.contains("AddPrincipal"));
        assert!(md.contains("RegisterServerCallback"));
        assert!(md.contains("TriggerServerCallback"));
        assert!(md.contains("AwaitServerCallback"));
        assert!(md.contains("AddStateBagChangeHandler"));
        assert!(md.contains("RemoveStateBagChangeHandler"));

        let lua = render_luals_meta(BUILTIN_API_DOCS);
        assert!(lua.starts_with("---@meta\n"));
        assert!(lua.contains("GlobalState = {}"));
        assert!(lua.contains("exports = {}"));
        assert!(lua.contains("lib = {}"));
        assert!(lua.contains("function RegisterNetEvent(eventName, handler) end"));
        assert!(lua.contains("function TriggerServerEvent(eventName, ...) end"));
        assert!(lua.contains("function GetShopZones() end"));
        assert!(lua.contains("function GetPlayerHeading(playerId) end"));
        assert!(lua.contains("function GetPlayerHealth(playerId) end"));
        assert!(lua.contains("function IsPlayerInVehicle(playerId) end"));
        assert!(lua.contains("function GetCurrentShopZone() end"));
        assert!(lua.contains("function AddBlipForCoord(x, y, z, label, sprite, colour) end"));
        assert!(lua.contains("function RemoveBlip(blipId) end"));
        assert!(lua.contains("function ShowNotification(text) end"));
        assert!(lua.contains("function ShowHelpText(text) end"));
        assert!(lua.contains("function SetPlayerRoutingBucket(playerId, bucket) end"));
        assert!(lua.contains("function GetPlayerRoutingBucket(playerId) end"));
        assert!(lua.contains("function SetEntityRoutingBucket(netId, bucket) end"));
        assert!(lua.contains("function GetCurrentResourceName() end"));
        assert!(lua.contains("function IsPlayerAceAllowed(playerId, object) end"));
        assert!(lua.contains("function RegisterServerCallback(name, handler) end"));
        assert!(lua.contains("function AwaitServerCallback(name, timeoutMs, ...) end"));
        assert!(lua.contains("function AddStateBagChangeHandler(keyFilter, bagFilter, handler) end"));
    }

    #[test]
    fn docgen_emits_typed_resource_exports_and_natives() {
        let root = unique_tmp_dir("exports");
        let res_dir = root.join("resources");
        let lib_dir = res_dir.join("sample-bank");
        let out_dir = root.join("out");
        fs::create_dir_all(&lib_dir).expect("mkdir");
        fs::write(
            lib_dir.join("resource.toml"),
            r#"
[resource]
api_version = 2
name = "sample-bank"
version = "2.1.0"
author = "Test"
description = "Sample banking exports"

[scripts]
server = ["server.lua"]

[exports]
server = [
  { name = "getBalance", params = ["playerId: integer"], returns = "integer", description = "Returns player balance." },
  { name = "transfer", params = ["fromId: integer", "toId: integer", "amount: integer"], returns = "boolean", description = "Transfers funds." }
]
"#,
        )
        .expect("write manifest");

        let report = generate_docs(&out_dir, Some(&res_dir)).expect("generate docs");
        assert_eq!(report.resource_count, 1);
        assert_eq!(report.export_count, 2);
        assert_eq!(report.written_files.len(), 18);

        let lua_meta = fs::read_to_string(out_dir.join("americasm_natives.lua")).expect("read lua");
        assert!(lua_meta.contains("---@class AmericasmExports_sample_bank"));
        assert!(lua_meta.contains("---@field getBalance fun(playerId: integer): integer"));
        assert!(lua_meta.contains("---@field [\"sample-bank\"] AmericasmExports_sample_bank"));
        assert!(lua_meta.contains("function AwaitServerCallback(name, timeoutMs, ...) end"));

        let ts_dts = fs::read_to_string(out_dir.join("americasm.d.ts")).expect("read ts");
        assert!(ts_dts.contains("interface AmericasmExports_sample_bank"));
        assert!(ts_dts.contains("getBalance(playerId: number): number;"));
        assert!(ts_dts.contains("\"sample-bank\": AmericasmExports_sample_bank;"));
        assert!(ts_dts.contains("declare function AwaitServerCallback("));

        let md = fs::read_to_string(out_dir.join("AMERICASM_LUA_API.md")).expect("read md");
        assert!(md.contains("## Resource Exports"));
        assert!(md.contains("### `sample-bank` (`v2.1.0`)"));
        assert!(md.contains("`exports[\"sample-bank\"].getBalance`"));

        // Legacy compatibility aliases must also exist and match.
        let cta_lua = fs::read_to_string(out_dir.join("cta_natives.lua")).expect("read cta lua");
        assert_eq!(cta_lua, lua_meta);
        let cta_md = fs::read_to_string(out_dir.join("CTA_LUA_API.md")).expect("read cta md");
        assert_eq!(cta_md, md);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn typescript_dts_has_zero_syntax_issues_and_full_parity_with_lua_meta() {
        let workspace_resources = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("tools/")
            .parent()
            .expect("workspace root")
            .join("resources");
        let resource_exports = scan_resource_exports(&workspace_resources).expect("scan exports");
        let lua_meta = render_luals_meta_with_exports(BUILTIN_API_DOCS, &resource_exports);
        let ts_dts = render_typescript_dts_with_exports(BUILTIN_API_DOCS, &resource_exports);

        // 1. Structural syntax integrity: balanced delimiters across the entire .d.ts file.
        let mut brace_depth = 0i32;
        let mut paren_depth = 0i32;
        let mut bracket_depth = 0i32;
        for line in ts_dts.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('*') || trimmed.starts_with("/**") || trimmed.starts_with("//") {
                continue;
            }
            // No raw Lua type syntax should leak into TypeScript declarations.
            assert!(
                !trimmed.contains("fun("),
                "raw Lua fun() leaked into TS line: {trimmed}"
            );
            assert!(
                !trimmed.contains("table<"),
                "raw Lua table<K,V> leaked into TS line: {trimmed}"
            );
            assert!(
                !trimmed.contains(": integer") && !trimmed.contains(": table"),
                "raw Lua primitive leaked into TS line: {trimmed}"
            );
            for ch in trimmed.chars() {
                match ch {
                    '{' => brace_depth += 1,
                    '}' => brace_depth -= 1,
                    '(' => paren_depth += 1,
                    ')' => paren_depth -= 1,
                    '[' => bracket_depth += 1,
                    ']' => bracket_depth -= 1,
                    _ => {}
                }
                assert!(brace_depth >= 0, "unbalanced '}}' on line: {trimmed}");
                assert!(paren_depth >= 0, "unbalanced ')' on line: {trimmed}");
                assert!(bracket_depth >= 0, "unbalanced ']' on line: {trimmed}");
            }
        }
        assert_eq!(brace_depth, 0, "unclosed '{{' in americasm.d.ts");
        assert_eq!(paren_depth, 0, "unclosed '(' in americasm.d.ts");
        assert_eq!(bracket_depth, 0, "unclosed '[' in americasm.d.ts");

        // 2. 100% parity with BUILTIN_API_DOCS & americasm_natives.lua.
        assert!(
            BUILTIN_API_DOCS.len() >= 78,
            "expected >= 78 built-in natives, got {}",
            BUILTIN_API_DOCS.len()
        );
        for entry in BUILTIN_API_DOCS {
            let lua_needle = format!("function {}(", entry.name);
            let ts_needle = format!("declare function {}(", entry.name);
            assert!(
                lua_meta.contains(&lua_needle),
                "missing {} in americasm_natives.lua",
                entry.name
            );
            assert!(
                ts_dts.contains(&ts_needle),
                "missing {} in americasm.d.ts",
                entry.name
            );
        }

        // 3. 100% parity with all scanned resource exports.
        let total_exports: usize = resource_exports
            .iter()
            .map(|r| r.server.len() + r.client.len())
            .sum();
        assert!(
            total_exports >= 110,
            "expected >= 110 bundled resource exports, got {total_exports}"
        );
        for res in &resource_exports {
            let iface = format!("interface AmericasmExports_{}", sanitize_lua_ident(&res.resource));
            assert!(ts_dts.contains(&iface), "missing {iface}");
            for exp in res.server.iter().chain(res.client.iter()) {
                let needle = format!("  {}(", exp.name);
                assert!(
                    ts_dts.contains(&needle),
                    "missing export {}.{} in americasm.d.ts",
                    res.resource,
                    exp.name
                );
            }
        }
    }
}
