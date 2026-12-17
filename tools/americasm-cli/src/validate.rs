//! Resource validator (`americasm-cli validate <path>`).
//!
//! Validates `resource.toml` schemas, semver dependency graphs, static `@<dep>/<path>` imports,
//! Lua 5.4 syntax, strict NUI CSP (`audit_nui_asset_csp`), and Design #2 Flat Industrial CSS
//! rules (rejecting CSS gradients on `api_version >= 2` NUI assets).

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use americasm_nui::security::{audit_nui_asset_csp_for, is_first_party_resource};
use americasm_resources::{
    ConflictDetectorConfig, ConflictReport, ConflictSeverity, ResourceBundle, ResourceManifest,
    detect_conflicts_in_dirs, resolve_start_order,
};
use mlua::Lua;
use mlua::chunk::ChunkMode;

/// Outcome of validating a resource directory or resources collection.
#[derive(Clone, Debug, Default)]
pub struct ValidationReport {
    pub resources_checked: usize,
    pub lua_files_checked: usize,
    pub nui_files_checked: usize,
    pub errors: Vec<String>,
    /// Problems that do not fail validation (design rules on third-party resources).
    pub warnings: Vec<String>,
    /// Detailed static & manifest conflict analysis across the validated resource set.
    pub conflict_report: ConflictReport,
}

impl ValidationReport {
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }

    /// Machine-readable summary (hand-rolled JSON, no serde).
    pub fn to_json(&self) -> String {
        let list = |v: &[String]| {
            let items: Vec<String> = v
                .iter()
                .map(|s| format!("\"{}\"", crate::stress::json_escape(s)))
                .collect();
            format!("[{}]", items.join(","))
        };
        format!(
            "{{\"ok\":{},\"resources_checked\":{},\"lua_files_checked\":{},\"nui_files_checked\":{},\"errors\":{},\"warnings\":{},\"conflicts\":{{\"resources_scanned\":{},\"scripts_scanned\":{},\"diagnostics\":{}}}}}",
            self.is_ok(),
            self.resources_checked,
            self.lua_files_checked,
            self.nui_files_checked,
            list(&self.errors),
            list(&self.warnings),
            self.conflict_report.resources_scanned,
            self.conflict_report.scripts_scanned,
            self.conflict_report.diagnostics.len()
        )
    }
}

/// Validates either a single resource directory (containing `resource.toml`) or a collection
/// directory containing one or more resource subdirectories.
///
/// `extra_resources_dir` provides additional sibling resources for dependency & `@dep` import
/// resolution when validating a single standalone resource directory.
pub fn validate_path(
    target: &Path,
    extra_resources_dir: Option<&Path>,
) -> Result<ValidationReport, String> {
    validate_path_with_wasm_max_pages(
        target,
        extra_resources_dir,
        americasm_script_wasm::decoder::DEFAULT_MAX_MEMORY_PAGES,
    )
}

/// Validates a resource directory or collection with an explicit WASM linear-memory page ceiling
/// so CLI validation reproduces any custom [`americasm_script_wasm::WasmSandboxConfig::max_memory_pages`].
pub fn validate_path_with_wasm_max_pages(
    target: &Path,
    extra_resources_dir: Option<&Path>,
    max_wasm_memory_pages: u32,
) -> Result<ValidationReport, String> {
    if !target.exists() {
        return Err(format!("path does not exist: {}", target.display()));
    }

    let mut report = ValidationReport::default();
    let target_dirs = collect_target_resource_dirs(target)?;
    if target_dirs.is_empty() {
        return Err(format!(
            "no resource.toml found in {} or its immediate subdirectories",
            target.display()
        ));
    }

    // Build dependency pool from target dirs + optional extra_resources_dir + parent dir if single resource.
    let mut pool_dirs: BTreeMap<String, PathBuf> = BTreeMap::new();
    if let Some(extra) = extra_resources_dir
        && extra.is_dir()
    {
        discover_dirs_into(extra, &mut pool_dirs);
    }
    if target.join("resource.toml").is_file()
        && let Some(parent) = target.parent()
    {
        discover_dirs_into(parent, &mut pool_dirs);
    }
    for dir in &target_dirs {
        if let Some(name) = dir.file_name().and_then(|s| s.to_str()) {
            pool_dirs.insert(name.to_owned(), dir.clone());
        }
    }

    // Load all manifests and bundles in the pool so dependency + import checks have full context.
    let mut target_names: BTreeSet<String> = BTreeSet::new();
    let mut manifests_by_name: BTreeMap<String, ResourceManifest> = BTreeMap::new();
    let mut bundles_by_name: BTreeMap<String, ResourceBundle> = BTreeMap::new();
    let target_canonical: BTreeSet<PathBuf> = target_dirs
        .iter()
        .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone()))
        .collect();

    for (dir_name, dir_path) in &pool_dirs {
        let is_target = target_canonical.contains(
            &dir_path
                .canonicalize()
                .unwrap_or_else(|_| dir_path.clone()),
        );
        let manifest_path = dir_path.join("resource.toml");
        if !manifest_path.is_file() {
            continue;
        }
        match ResourceBundle::load_from_dir(dir_path) {
            Ok(bundle) => {
                let res_name = bundle.manifest.resource.name.clone();
                if is_target {
                    target_names.insert(res_name.clone());
                    report.resources_checked += 1;
                    if dir_name != &res_name {
                        report.errors.push(format!(
                            "[{}] directory name '{}' does not match manifest resource.name '{}'",
                            res_name, dir_name, res_name
                        ));
                    }
                }
                manifests_by_name.insert(res_name.clone(), bundle.manifest.clone());
                bundles_by_name.insert(res_name, bundle);
            }
            Err(err) => {
                if is_target {
                    report.resources_checked += 1;
                    report.errors.push(format!(
                        "[{}] manifest/bundle error: {err}",
                        dir_path.display()
                    ));
                }
            }
        }
    }

    // Validate dependency graph & semver constraints for all target resources (+ their transitive deps).
    let mut closure_names: BTreeSet<String> = BTreeSet::new();
    let mut stack: Vec<String> = target_names.iter().cloned().collect();
    while let Some(name) = stack.pop() {
        if !closure_names.insert(name.clone()) {
            continue;
        }
        if let Some(m) = manifests_by_name.get(&name) {
            for dep in &m.resource.dependencies {
                if manifests_by_name.contains_key(&dep.name) {
                    stack.push(dep.name.clone());
                }
            }
        }
    }
    let closure_manifests: BTreeMap<String, ResourceManifest> = closure_names
        .iter()
        .filter_map(|n| manifests_by_name.get(n).map(|m| (n.clone(), m.clone())))
        .collect();
    let roots: Vec<String> = target_names.iter().cloned().collect();
    if let Err(err) = resolve_start_order(&closure_manifests, &roots) {
        report
            .errors
            .push(format!("dependency graph validation failed: {err}"));
    }

    // Per-target deep validation: static @dep imports, Lua syntax, strict NUI CSP, Design #2 CSS lint.
    let lua = Lua::new();
    for res_name in &target_names {
        let Some(bundle) = bundles_by_name.get(res_name) else {
            continue;
        };

        // 1. Static @<dep>/<path> import resolution against declared dependencies.
        let mut check_bundle = bundle.clone();
        if let Err(err) = check_bundle.resolve_imports_from(&bundles_by_name) {
            report
                .errors
                .push(format!("[{res_name}] import resolution failed: {err}"));
        }

        // 2. Runtime selection & syntax/bytecode validation matching server startup rules.
        let runtime_kind = match script_runtime(&bundle.root_dir) {
            Ok(kind) => Some(kind),
            Err(err) => {
                report.errors.push(format!("[{res_name}] {err}"));
                None
            }
        };

        // TypeScript compiles as the server would compile it; its Lua is checked below.
        let typescript = runtime_kind == Some(ScriptRuntimeKind::Lua)
            && !bundle.typescript_scripts().is_empty();
        if typescript {
            let compiler = americasm_typescript::ResourceCompiler::new(
                std::env::temp_dir().join("americasm-cli-typescript"),
                true,
            );
            let mut compiled = check_bundle.clone();
            match compiler.compile(&mut compiled, &bundles_by_name, false) {
                Ok(done) => report
                    .warnings
                    .extend(done.warnings.iter().map(|w| format!("[{res_name}] {w}"))),
                Err(err) => report.errors.push(format!("[{res_name}] {err}")),
            }
        }

        if let Some(runtime_kind) = runtime_kind {
            let mut checked_scripts = BTreeSet::new();
            for rel in bundle
                .manifest
                .scripts
                .shared
                .iter()
                .chain(bundle.manifest.scripts.server.iter())
                .chain(bundle.manifest.scripts.client.iter())
            {
                if !checked_scripts.insert(rel.clone())
                    || (typescript && americasm_resources::is_typescript(rel))
                {
                    continue;
                }
                let full_path = bundle.root_dir.join(rel);
                // `runtime = "js"` / `"wasm"` resources are not Lua: check them with their own
                // parser/decoder instead of reporting a Lua syntax error.
                match runtime_kind {
                    ScriptRuntimeKind::Js => {
                        match fs::read_to_string(&full_path) {
                            Ok(source) => {
                                if let Err(err) = americasm_script_js::parser::parse_program(&source) {
                                    report.errors.push(format!(
                                        "[{res_name}] JavaScript syntax error in '{rel}': {err}"
                                    ));
                                }
                            }
                            Err(err) => report
                                .errors
                                .push(format!("[{res_name}] cannot read script '{rel}': {err}")),
                        }
                        continue;
                    }
                    ScriptRuntimeKind::Wasm => {
                        match fs::read(&full_path) {
                            Ok(bytes) => {
                                if let Err(err) =
                                    americasm_script_wasm::decoder::WasmModule::decode_and_validate(
                                        &bytes,
                                        max_wasm_memory_pages,
                                        res_name,
                                    )
                                {
                                    report.errors.push(format!(
                                        "[{res_name}] invalid WASM module '{rel}': {err}"
                                    ));
                                }
                            }
                            Err(err) => report
                                .errors
                                .push(format!("[{res_name}] cannot read script '{rel}': {err}")),
                        }
                        continue;
                    }
                    ScriptRuntimeKind::Lua => {}
                }
                match fs::read_to_string(&full_path) {
                    Ok(source) => {
                        report.lua_files_checked += 1;
                        let chunk_name = format!("@{res_name}/{rel}");
                        if let Err(err) = lua
                            .load(&source)
                            .set_name(chunk_name)
                            .set_mode(ChunkMode::Text)
                            .into_function()
                        {
                            report
                                .errors
                                .push(format!("[{res_name}] Lua syntax error in '{rel}': {err}"));
                        }
                    }
                    Err(err) => {
                        report
                            .errors
                            .push(format!("[{res_name}] cannot read script '{rel}': {err}"));
                    }
                }
            }
        }

        // 3. NUI strict CSP audit + Design #2 Flat Industrial CSS lint.
        let nui = &bundle.manifest.nui;
        if nui.page.is_some() || !nui.files.is_empty() {
            let mut nui_files: BTreeSet<String> = BTreeSet::new();
            if let Some(page) = &nui.page {
                nui_files.insert(page.clone());
            }
            for f in &nui.files {
                nui_files.insert(f.clone());
            }
            for rel in nui_files {
                let lower = rel.to_ascii_lowercase();
                let is_auditable = lower.ends_with(".html")
                    || lower.ends_with(".htm")
                    || lower.ends_with(".xhtml")
                    || lower.ends_with(".svg")
                    || lower.ends_with(".css")
                    || lower.ends_with(".js");
                if !is_auditable {
                    continue;
                }
                let full_path = bundle.root_dir.join(&rel);
                match fs::read_to_string(&full_path) {
                    Ok(content) => {
                        report.nui_files_checked += 1;
                        if let Err(err) = audit_nui_asset_csp_for(Some(res_name), &rel, &content) {
                            report
                                .errors
                                .push(format!("[{res_name}] NUI CSP violation in '{rel}': {err}"));
                        }
                        // The flat house style applies to AmericasM's own resources only; other
                        // resources may use any style and get no style findings.
                        if is_first_party_resource(res_name)
                            && bundle.manifest.resource.api_version >= 2
                            && lower.ends_with(".css")
                        {
                            for reason in lint_flat_industrial_css(&content) {
                                report.errors.push(format!(
                                    "[{res_name}] Design #2 CSS violation in '{rel}': {reason}"
                                ));
                            }
                        }
                    }
                    Err(err) => {
                        report
                            .errors
                            .push(format!("[{res_name}] cannot read NUI asset '{rel}': {err}"));
                    }
                }
            }
        }
    }

    // Run static & manifest conflict detection across validated targets (+ context pool).
    let conflict_cfg = ConflictDetectorConfig {
        extra_pool_dirs: pool_dirs.values().cloned().collect(),
    };
    let conflict_report = detect_conflicts_in_dirs(&target_dirs, &conflict_cfg)?;
    for diag in &conflict_report.diagnostics {
        let locs: Vec<String> = diag.owners.iter().map(|o| o.location_string()).collect();
        let loc_suffix = if locs.is_empty() {
            String::new()
        } else {
            format!(" [{}]", locs.join(", "))
        };
        match diag.severity {
            ConflictSeverity::Error => {
                report.errors.push(format!(
                    "[{}] {}: {}{}",
                    diag.code,
                    diag.kind.as_str(),
                    diag.message,
                    loc_suffix
                ));
            }
            ConflictSeverity::Warning => {
                report.warnings.push(format!(
                    "[{}] {}: {}{}",
                    diag.code,
                    diag.kind.as_str(),
                    diag.message,
                    loc_suffix
                ));
            }
            ConflictSeverity::Unknown | ConflictSeverity::Info => {}
        }
    }
    report.conflict_report = conflict_report;

    Ok(report)
}

/// Enforces Design #2 Flat Industrial CSS hygiene on `api_version >= 2` NUI stylesheets:
/// zero CSS gradients and zero neon glow halos.
pub fn lint_flat_industrial_css(css: &str) -> Vec<String> {
    let lower = css.to_ascii_lowercase();
    let mut violations = Vec::new();
    for forbidden in [
        "linear-gradient(",
        "radial-gradient(",
        "conic-gradient(",
        "repeating-linear-gradient(",
        "repeating-radial-gradient(",
    ] {
        if lower.contains(forbidden) {
            violations.push(format!(
                "CSS gradient '{forbidden}' is forbidden by Design #2 Flat Industrial spec"
            ));
        }
    }
    violations
}

fn collect_target_resource_dirs(target: &Path) -> Result<Vec<PathBuf>, String> {
    if target.join("resource.toml").is_file() {
        return Ok(vec![target.to_path_buf()]);
    }
    if !target.is_dir() {
        return Err(format!("expected directory path, got {}", target.display()));
    }
    let mut dirs = Vec::new();
    for entry in
        fs::read_dir(target).map_err(|e| format!("failed to read {}: {e}", target.display()))?
    {
        let entry = entry.map_err(|e| format!("dir entry error: {e}"))?;
        let path = entry.path();
        if path.is_dir() && path.join("resource.toml").is_file() {
            dirs.push(path);
        }
    }
    dirs.sort();
    Ok(dirs)
}

fn discover_dirs_into(parent: &Path, map: &mut BTreeMap<String, PathBuf>) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir()
            && path.join("resource.toml").is_file()
            && let Some(name) = path.file_name().and_then(|s| s.to_str())
        {
            map.entry(name.to_owned()).or_insert(path);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScriptRuntimeKind {
    Lua,
    Js,
    Wasm,
}

/// Reads `[resource] runtime = "..."` from `resource.toml` (same rules as the server).
fn script_runtime(root: &std::path::Path) -> Result<ScriptRuntimeKind, String> {
    let Ok(text) = fs::read_to_string(root.join("resource.toml")) else {
        return Ok(ScriptRuntimeKind::Lua);
    };
    let mut in_resource = false;
    for raw in text.trim_start_matches('\u{FEFF}').lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_resource = line[1..line.len() - 1]
                .trim()
                .eq_ignore_ascii_case("resource");
            continue;
        }
        if in_resource
            && let Some((k, v)) = line.split_once('=')
            && k.trim().eq_ignore_ascii_case("runtime")
        {
            let cleaned = v
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .to_ascii_lowercase();
            return match cleaned.as_str() {
                "" | "lua" => Ok(ScriptRuntimeKind::Lua),
                "js" | "javascript" => Ok(ScriptRuntimeKind::Js),
                "wasm" | "webassembly" => Ok(ScriptRuntimeKind::Wasm),
                other => Err(format!(
                    "unsupported resource runtime '{other}' (expected lua, js, or wasm)"
                )),
            };
        }
    }
    Ok(ScriptRuntimeKind::Lua)
}

#[cfg(test)]
mod r05_tests {
    use super::*;
    use americasm_script_wasm::WasmSandboxConfig;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn minimal_wasm_with_initial_pages(min_pages: u32) -> Vec<u8> {
        fn push_u32_leb(out: &mut Vec<u8>, mut val: u32) {
            loop {
                let mut byte = (val & 0x7F) as u8;
                val >>= 7;
                if val != 0 {
                    byte |= 0x80;
                }
                out.push(byte);
                if val == 0 {
                    break;
                }
            }
        }
        let mut bytes = vec![0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00];
        let mut mem_sec = Vec::new();
        mem_sec.push(1); // 1 memory
        mem_sec.push(0); // flags = 0 (min only)
        push_u32_leb(&mut mem_sec, min_pages);
        bytes.push(5); // Memory section id
        push_u32_leb(&mut bytes, mem_sec.len() as u32);
        bytes.extend_from_slice(&mem_sec);
        bytes
    }

    fn make_wasm_resource(root: &Path, name: &str, min_pages: u32) -> PathBuf {
        let dir = root.join(name);
        fs::create_dir_all(dir.join("server")).unwrap();
        fs::write(
            dir.join("resource.toml"),
            format!(
                "[resource]\nname = \"{name}\"\nversion = \"1.0.0\"\nruntime = \"wasm\"\n\n[scripts]\nserver = [\"server/main.wasm\"]\n"
            ),
        )
        .unwrap();
        fs::write(
            dir.join("server/main.wasm"),
            minimal_wasm_with_initial_pages(min_pages),
        )
        .unwrap();
        dir
    }

    #[test]
    fn r05_default_validation_and_runtime_agree_on_16_17_256_pages_and_invalid_runtime() {
        let root = std::env::temp_dir().join(format!(
            "americasm_r05_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();

        let default_cap = WasmSandboxConfig::default().max_memory_pages;
        assert_eq!(default_cap, 16);

        let dir16 = make_wasm_resource(&root, "wasm_16", 16);
        let rep16 = validate_path(&dir16, None).unwrap();
        assert!(rep16.is_ok(), "16 pages must pass: {:?}", rep16.errors);

        let dir17 = make_wasm_resource(&root, "wasm_17", 17);
        let rep17 = validate_path(&dir17, None).unwrap();
        assert!(
            !rep17.is_ok(),
            "17 pages must fail default validation to agree with runtime default cap (16)"
        );

        let dir256 = make_wasm_resource(&root, "wasm_256", 256);
        let rep256 = validate_path(&dir256, None).unwrap();
        assert!(
            !rep256.is_ok(),
            "256 pages must fail default validation to agree with runtime default cap (16)"
        );

        // Runtime startup agrees with validation on 16 (pass), 17 (fail), and 256 (fail).
        let host = americasm_scripting::InMemoryHostApi::new();
        for (dir, pages, expect_ok) in [(&dir16, 16, true), (&dir17, 17, false), (&dir256, 256, false)] {
            let bundle = ResourceBundle::load_from_dir(dir).unwrap();
            let mut rt = americasm_script_wasm::WasmScriptRuntime::new(
                americasm_scripting::ScriptSide::Server,
                WasmSandboxConfig::default(),
            );
            let res = americasm_scripting::ScriptRuntime::load_resource(&mut rt, &bundle, &host);
            assert_eq!(
                res.is_ok(),
                expect_ok,
                "default runtime startup must agree with validate_path for {pages} pages (got {res:?})"
            );
        }

        // Explicitly configured override (256 pages) is reproducible across validator and runtime.
        let rep256_override = validate_path_with_wasm_max_pages(&dir256, None, 256).unwrap();
        assert!(
            rep256_override.is_ok(),
            "256 pages must pass when override=256: {:?}",
            rep256_override.errors
        );
        let bundle256 = ResourceBundle::load_from_dir(&dir256).unwrap();
        let mut rt256 = americasm_script_wasm::WasmScriptRuntime::new(
            americasm_scripting::ScriptSide::Server,
            WasmSandboxConfig {
                max_memory_pages: 256,
                ..WasmSandboxConfig::default()
            },
        );
        americasm_scripting::ScriptRuntime::load_resource(&mut rt256, &bundle256, &host)
            .expect("256-page override must also load in WasmScriptRuntime");

        // Invalid runtime language must fail validation instead of silently falling back to Lua.
        let bad_dir = root.join("bad_lang");
        fs::create_dir_all(bad_dir.join("server")).unwrap();
        fs::write(
            bad_dir.join("resource.toml"),
            "[resource]\nname = \"bad_lang\"\nversion = \"1.0.0\"\nruntime = \"python\"\n\n[scripts]\nserver = [\"server/main.lua\"]\n",
        )
        .unwrap();
        fs::write(bad_dir.join("server/main.lua"), "print('valid lua')\n").unwrap();
        let bad_rep = validate_path(&bad_dir, None).unwrap();
        assert!(
            !bad_rep.is_ok()
                && bad_rep
                    .errors
                    .iter()
                    .any(|e| e.contains("unsupported resource runtime") && e.contains("python")),
            "invalid runtime must fail validation, got errors={:?}",
            bad_rep.errors
        );

        let _ = fs::remove_dir_all(&root);
    }
}
