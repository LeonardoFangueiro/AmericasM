//! FiveM-style `fxmanifest.lua` import: conversion, rendering round trip, catalog discovery.

use std::fs;
use std::path::{Path, PathBuf};

use americasm_resources::{
    ResourceCatalog, convert_fxmanifest_dir, parse_resource_toml, render_resource_toml,
};

fn unique_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "americasm_fxmanifest_test_{label}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(root: &Path, rel: &str, body: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn sample_resource(root: &Path) {
    write(
        root,
        "fxmanifest.lua",
        r#"
fx_version 'cerulean'
game 'gta5'
lua54 'yes'
author 'Example Studio'
description 'Garage script'
version '1.4'

shared_scripts { '@ox_lib/init.lua', 'config.lua' }
client_scripts { 'client/*.lua' }
server_script 'server/main.lua'

ui_page 'html/index.html'
files { 'html/**/*' }

dependencies { '/server:5848', '/onesync', 'ox_lib' }
server_exports { 'GetGarage' }
provide 'garages'
"#,
    );
    write(root, "config.lua", "Config = {}");
    write(root, "client/main.lua", "print('client')");
    write(root, "client/menu.lua", "print('menu')");
    write(root, "server/main.lua", "print('server')");
    write(root, "html/index.html", "<!doctype html><html></html>");
    write(root, "html/css/style.css", "body { color: #fff; }");
    write(root, "html/js/app.js", "console.log('ui');");
}

#[test]
fn converts_globs_imports_and_dependencies() {
    let root = unique_temp_dir("convert");
    sample_resource(&root);

    let conv = convert_fxmanifest_dir(&root, "my_garage").unwrap();
    let m = &conv.manifest;
    assert_eq!(m.resource.api_version, 2);
    assert_eq!(m.resource.name, "my_garage");
    assert_eq!(m.resource.version, "1.4.0");
    assert_eq!(m.resource.author, "Example Studio");
    assert_eq!(m.scripts.shared, ["config.lua"]);
    assert_eq!(m.scripts.client, ["client/main.lua", "client/menu.lua"]);
    assert_eq!(m.scripts.server, ["server/main.lua"]);
    assert_eq!(m.nui.page.as_deref(), Some("html/index.html"));
    assert!(m.capabilities.nui);
    for f in ["html/index.html", "html/css/style.css", "html/js/app.js"] {
        assert!(m.nui.files.iter().any(|x| x == f), "missing {f}");
    }

    // ox_lib maps onto americasm-lib; the compat layer is always imported first.
    let deps: Vec<String> = m
        .resource
        .dependencies
        .iter()
        .map(|d| d.name.clone())
        .collect();
    assert!(deps.contains(&"americasm-lib".to_owned()), "{deps:?}");
    assert!(
        deps.contains(&"americasm-compat-fivem".to_owned()),
        "{deps:?}"
    );
    assert!(!deps.iter().any(|d| d.starts_with('/')));
    assert_eq!(
        m.imports.shared[0],
        "@americasm-compat-fivem/shared/compat.lua"
    );
    assert!(
        m.imports
            .shared
            .contains(&"@americasm-lib/init.lua".to_owned())
    );
    assert!(
        m.imports
            .server
            .contains(&"@americasm-compat-fivem/server/install.lua".to_owned())
    );
    // The named natives load between the compat shims and the installer that publishes them.
    let client_imports: Vec<&str> = m.imports.client.iter().map(String::as_str).collect();
    let at = |p: &str| client_imports.iter().position(|i| *i == p);
    let shims = at("@americasm-compat-fivem/client/compat.lua").expect("client compat import");
    let named =
        at("@americasm-compat-fivem/client/natives_named.lua").expect("named natives import");
    let install = at("@americasm-compat-fivem/client/install.lua").expect("client install import");
    assert!(shims < named && named < install, "{client_imports:?}");
    assert_eq!(m.exports.server[0].name, "GetGarage");

    assert!(
        conv.notes.iter().any(|n| n.contains("provide")),
        "{:?}",
        conv.notes
    );
    assert!(
        conv.notes.iter().any(|n| n.contains("/onesync")),
        "{:?}",
        conv.notes
    );

    // The rendered resource.toml reads back to the same manifest.
    let text = render_resource_toml(m, conv.runtime, &["header".to_owned()]);
    let reparsed = parse_resource_toml(&text).unwrap();
    assert_eq!(&reparsed, m);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn stream_folder_is_streamed_without_listing_files() {
    let root = unique_temp_dir("stream");
    sample_resource(&root);
    write(&root, "stream/cars/sultan.yft", "model");
    write(&root, "stream/cars/sultan.ytd", "textures");
    write(&root, "stream/notes.txt", "skip me");
    write(&root, "stream/evil.dll", "skip me");
    write(&root, "stream/.hidden", "skip me");

    let conv = convert_fxmanifest_dir(&root, "my_cars").unwrap();
    assert_eq!(conv.manifest.stream.dirs, ["stream"]);
    assert!(conv.manifest.capabilities.stream);
    let text = render_resource_toml(&conv.manifest, conv.runtime, &[]);
    fs::write(root.join("resource.toml"), &text).unwrap();
    assert_eq!(parse_resource_toml(&text).unwrap(), conv.manifest);

    let bundle = americasm_resources::ResourceBundle::load_from_dir(&root).unwrap();
    assert_eq!(
        bundle.manifest.stream.assets,
        ["stream/cars/sultan.yft", "stream/cars/sultan.ytd"]
    );
    assert_eq!(
        bundle.files["stream/cars/sultan.yft"].kind,
        americasm_resources::FileKind::StreamAsset
    );

    // Dropping in a new file only needs a reload, not a manifest edit.
    write(&root, "stream/peds/custom_ped.ydd", "ped");
    let reloaded = americasm_resources::ResourceBundle::load_from_dir(&root).unwrap();
    assert!(reloaded.files.contains_key("stream/peds/custom_ped.ydd"));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn js_only_resources_select_the_js_runtime() {
    let root = unique_temp_dir("js");
    write(
        &root,
        "fxmanifest.lua",
        "fx_version 'cerulean'\ngame 'gta5'\nclient_script 'client.js'\nserver_script 'server.js'\n",
    );
    write(&root, "client.js", "");
    write(&root, "server.js", "");
    let conv = convert_fxmanifest_dir(&root, "jsres").unwrap();
    assert_eq!(conv.runtime, Some("js"));
    assert!(
        conv.manifest.imports.is_empty(),
        "JS resources skip the Lua compat imports"
    );
    let text = render_resource_toml(&conv.manifest, conv.runtime, &[]);
    assert!(text.contains("runtime = \"js\""));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn legacy_resource_lua_and_path_traversal() {
    let root = unique_temp_dir("legacy");
    write(
        &root,
        "__resource.lua",
        "resource_manifest_version '44febabe-d386-4d18-afbe-5e627f4af937'\nclient_script 'cl.lua'\n",
    );
    write(&root, "cl.lua", "");
    let conv = convert_fxmanifest_dir(&root, "legacy").unwrap();
    assert_eq!(conv.source_file, "__resource.lua");
    assert_eq!(conv.manifest.scripts.client, ["cl.lua"]);

    write(
        &root,
        "fxmanifest.lua",
        "fx_version 'cerulean'\nclient_script '../../outside.lua'\n",
    );
    assert!(convert_fxmanifest_dir(&root, "legacy").is_err());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn provide_resolves_only_unambiguous_missing_names() {
    let mut manifests = std::collections::BTreeMap::new();
    for name in ["first", "second"] {
        let provider = parse_resource_toml(&format!(
            "[resource]\nname = '{name}'\nversion = '1.0.0'\nprovides = ['legacy']\n"
        )).unwrap();
        manifests.insert(name.to_owned(), provider);
    }
    let target = ["legacy".to_owned()];
    let error = americasm_resources::resolve_start_order(&manifests, &target).unwrap_err();
    assert!(error.to_string().contains("multiple providers"), "{error}");
    let real = parse_resource_toml("[resource]\nname = 'legacy'\nversion = '1.0.0'\n").unwrap();
    manifests.insert("legacy".into(), real);
    assert_eq!(americasm_resources::resolve_start_order(&manifests, &target).unwrap(), target);
}

#[test]
fn provide_resolves_dependencies_after_manifest_round_trip() {
    let root = unique_temp_dir("provide");
    let provider = root.join("replacement");
    write(&provider, "fxmanifest.lua", "fx_version 'cerulean'\ngame 'gta5'\nversion '1.0.0'\nprovide 'legacy'\nserver_script 'main.js'");
    write(&provider, "main.js", "");
    write(&root, "consumer/resource.toml", "[resource]\nname = \"consumer\"\nversion = \"1.0.0\"\ndependencies = [\"legacy\"]\n[scripts]\nserver = [\"main.lua\"]\n");
    write(&root, "consumer/main.lua", "");
    let mut catalog = ResourceCatalog::new(&root);
    for _ in 0..2 {
        let (_, errors) = catalog.refresh();
        assert!(errors.is_empty(), "{errors:?}");
        let manifests = catalog.discovered().iter()
            .map(|(name, bundle)| (name.clone(), bundle.manifest.clone()))
            .collect();
        let order = americasm_resources::resolve_start_order(&manifests, &["consumer".into()]).unwrap();
        assert_eq!(order, ["replacement", "consumer"]);
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn catalog_imports_fxmanifest_and_scans_category_folders() {
    let resources = unique_temp_dir("catalog");
    // Native resource at the top level.
    write(
        &resources,
        "native-res/resource.toml",
        "[resource]\nname = \"native-res\"\nversion = \"1.0.0\"\n\n[scripts]\nserver = [\"s.lua\"]\n",
    );
    write(&resources, "native-res/s.lua", "");
    // FiveM resource inside a [category] folder; its dependency is satisfied by a stub.
    sample_resource(&resources.join("[garages]").join("my_garage"));
    // Category folders are not resources themselves.
    write(&resources, "[garages]/README.txt", "category");

    let mut catalog = ResourceCatalog::new(&resources);
    let (count, errors) = catalog.refresh();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(count, 2);
    assert!(catalog.discovered().contains_key("my_garage"));
    let generated = resources.join("[garages]/my_garage/resource.toml");
    let text = fs::read_to_string(&generated).unwrap();
    assert!(text.starts_with("# Generated by AmericasM from fxmanifest.lua"));

    // A second refresh reads the generated file instead of regenerating it.
    fs::write(&generated, text.replace("Garage script", "Edited by owner")).unwrap();
    let (count2, errors2) = catalog.refresh();
    assert_eq!(count2, 2);
    assert!(errors2.is_empty(), "{errors2:?}");
    assert_eq!(
        catalog.discovered()["my_garage"]
            .manifest
            .resource
            .description,
        "Edited by owner"
    );

    // Disabled import leaves FiveM-only folders alone.
    let fresh = unique_temp_dir("catalog_off");
    sample_resource(&fresh.join("other_res"));
    let mut off = ResourceCatalog::new(&fresh);
    off.set_import_fxmanifest(false);
    assert_eq!(off.refresh().0, 0);
    assert!(!fresh.join("other_res/resource.toml").exists());

    let _ = fs::remove_dir_all(&resources);
    let _ = fs::remove_dir_all(&fresh);
}

#[test]
fn framework_resources_import_the_bridge_once() {
    let esx = unique_temp_dir("esx");
    write(
        &esx,
        "fxmanifest.lua",
        r#"
fx_version 'cerulean'
game 'gta5'
shared_scripts { '@es_extended/imports.lua', '@es_extended/locale.lua', 'locales/*.lua' }
server_script 'server.lua'
dependency 'es_extended'
"#,
    );
    write(&esx, "locales/en.lua", "Locales['en'] = {}");
    write(
        &esx,
        "server.lua",
        "ESX.RegisterServerCallback('a', function(s, cb) cb(1) end)",
    );
    let conv = convert_fxmanifest_dir(&esx, "esx-shop").unwrap();
    let shared = &conv.manifest.imports.shared;
    assert_eq!(
        shared,
        &vec![
            "@americasm-compat-fivem/shared/compat.lua".to_owned(),
            "@americasm-compat-fivem/shared/cfxlua.lua".to_owned(),
            "@americasm-compat-framework/shared/framework.lua".to_owned(),
            "@americasm-compat-framework/shared/locale.lua".to_owned(),
        ]
    );
    let deps: Vec<String> = conv
        .manifest
        .resource
        .dependencies
        .iter()
        .map(|d| d.name.clone())
        .collect();
    assert_eq!(
        deps.iter()
            .filter(|d| *d == "americasm-compat-framework")
            .count(),
        1
    );
    assert!(!deps.iter().any(|d| d == "es_extended"));

    // QBCore resources usually declare nothing; the script call is enough.
    let qb = unique_temp_dir("qb");
    write(
        &qb,
        "fxmanifest.lua",
        "fx_version 'cerulean'\ngame 'gta5'\nclient_script 'client.lua'\n",
    );
    write(
        &qb,
        "client.lua",
        "local QBCore = exports['qb-core']:GetCoreObject()",
    );
    let conv = convert_fxmanifest_dir(&qb, "qb-hud").unwrap();
    assert!(
        conv.manifest
            .imports
            .shared
            .contains(&"@americasm-compat-framework/shared/framework.lua".to_owned())
    );

    // A plain resource gets no bridge.
    let plain = unique_temp_dir("plain");
    write(
        &plain,
        "fxmanifest.lua",
        "fx_version 'cerulean'\ngame 'gta5'\nclient_script 'client.lua'\n",
    );
    write(&plain, "client.lua", "print('hi')");
    let conv = convert_fxmanifest_dir(&plain, "plain").unwrap();
    assert!(
        !conv
            .manifest
            .imports
            .shared
            .iter()
            .any(|i| i.contains("compat-framework"))
    );
    for dir in [esx, qb, plain] {
        let _ = fs::remove_dir_all(dir);
    }
}

#[test]
fn mysql_resources_get_the_mysql_api_and_database_access() {
    // oxmysql style: the lib is listed as a server script and the dependency is declared.
    let ox = unique_temp_dir("ox");
    write(
        &ox,
        "fxmanifest.lua",
        r#"
fx_version 'cerulean'
game 'gta5'
server_scripts { '@oxmysql/lib/MySQL.lua', 'server.lua' }
client_script 'client.lua'
dependency 'oxmysql'
"#,
    );
    write(
        &ox,
        "server.lua",
        "MySQL.query('SELECT 1 FROM users', {}, function() end)",
    );
    write(&ox, "client.lua", "print('client')");
    let conv = convert_fxmanifest_dir(&ox, "ox-shop").unwrap();
    assert_eq!(
        conv.manifest.imports.server,
        vec![
            "@americasm-compat-fivem/server/compat.lua".to_owned(),
            "@americasm-compat-fivem/server/install.lua".to_owned(),
            "@americasm-mysql/lib/MySQL.lua".to_owned(),
        ]
    );
    assert!(
        !conv
            .manifest
            .imports
            .client
            .iter()
            .any(|i| i.contains("mysql"))
    );
    assert!(conv.manifest.capabilities.db);
    let deps: Vec<String> = conv
        .manifest
        .resource
        .dependencies
        .iter()
        .map(|d| d.name.clone())
        .collect();
    assert_eq!(deps.iter().filter(|d| *d == "americasm-mysql").count(), 1);
    assert!(!deps.iter().any(|d| d == "oxmysql"));
    assert!(
        !conv.notes.iter().any(|n| n.contains("no MySQL driver")),
        "{:?}",
        conv.notes
    );

    // ghmattimysql style: nothing declared, only an export call in a script.
    let gh = unique_temp_dir("gh");
    write(
        &gh,
        "fxmanifest.lua",
        "fx_version 'cerulean'\ngame 'gta5'\nserver_script 'server.lua'\n",
    );
    write(
        &gh,
        "server.lua",
        "exports.ghmattimysql:execute('SELECT * FROM bans', {}, function(r) end)",
    );
    let conv = convert_fxmanifest_dir(&gh, "gh-bans").unwrap();
    assert!(
        conv.manifest
            .imports
            .server
            .contains(&"@americasm-mysql/lib/MySQL.lua".to_owned())
    );
    assert!(conv.manifest.capabilities.db);

    // A resource without MySQL gets neither.
    let plain = unique_temp_dir("nosql");
    write(
        &plain,
        "fxmanifest.lua",
        "fx_version 'cerulean'\ngame 'gta5'\nserver_script 'server.lua'\n",
    );
    write(&plain, "server.lua", "print('hi')");
    let conv = convert_fxmanifest_dir(&plain, "plain").unwrap();
    assert!(
        !conv
            .manifest
            .imports
            .server
            .iter()
            .any(|i| i.contains("mysql"))
    );
    assert!(!conv.manifest.capabilities.db);
    for dir in [ox, gh, plain] {
        let _ = fs::remove_dir_all(dir);
    }
}

#[test]
fn data_files_list_vehicles_meta_names_and_report_other_types() {
    let pack = unique_temp_dir("cars");
    write(
        &pack,
        "fxmanifest.lua",
        r#"
fx_version 'cerulean'
game 'gta5'
files { 'data/**/*.meta' }
data_file 'HANDLING_FILE' 'data/handling.meta'
data_file 'VEHICLE_METADATA_FILE' 'data/**/vehicles.meta'
data_file 'CARCOLS_FILE' 'data/missing.meta'
client_script 'vehicle_names.lua'
"#,
    );
    write(
        &pack,
        "vehicle_names.lua",
        "AddTextEntry('MYCAR', 'My Car')",
    );
    write(&pack, "data/handling.meta", "<CHandlingDataMgr/>");
    write(
        &pack,
        "data/mycar/vehicles.meta",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<CVehicleModelInfo__InitDataList>
  <InitDatas>
    <Item>
      <modelName>MyCar</modelName>
      <txdName>mycar</txdName>
      <handlingId>MYCAR</handlingId>
      <gameName>MYCAR</gameName>
      <vehicleMakeName>TRUFFADE</vehicleMakeName>
      <type>VEHICLE_TYPE_CAR</type>
      <vehicleClass>VC_SUPER</vehicleClass>
      <drivers><Item><driverName>S_M_Y_Cop_01</driverName></Item></drivers>
    </Item>
    <Item>
      <modelName>mybike</modelName>
      <gameName>MYBIKE</gameName>
      <type>VEHICLE_TYPE_BIKE</type>
    </Item>
  </InitDatas>
</CVehicleModelInfo__InitDataList>"#,
    );
    let conv = convert_fxmanifest_dir(&pack, "my-cars").unwrap();
    assert_eq!(
        conv.manifest.scripts.shared,
        vec!["americasm_data_files.lua".to_owned()]
    );
    let (rel, script) = conv
        .generated_files
        .iter()
        .find(|(rel, _)| rel == "americasm_data_files.lua")
        .expect("generated data file script");
    assert_eq!(rel, "americasm_data_files.lua");
    assert!(script.contains(r#"{ model = "mycar", name = "MYCAR", make = "TRUFFADE", handling = "MYCAR", type = "VEHICLE_TYPE_CAR", class = "VC_SUPER" }"#), "{script}");
    assert!(script.contains(r#"model = "mybike""#), "{script}");
    assert!(
        script.contains(r#"kind = "HANDLING_FILE", path = "data/handling.meta""#),
        "{script}"
    );
    let notes = conv.notes.join("\n");
    assert!(notes.contains("2 vehicle name(s) known"), "{notes}");
    assert!(notes.contains("handling data is not loaded yet"), "{notes}");
    assert!(!notes.contains("has no AmericasM equivalent"), "{notes}");
    let _ = fs::remove_dir_all(pack);
}

#[test]
fn data_file_types_parse_entries_and_are_reported_not_applied() {
    use americasm_resources::parse_data_file_summary as sum;
    let names = |kind: &str, xml: &str| sum(kind, xml).unwrap().names;
    assert_eq!(
        names(
            "HANDLING_FILE",
            "<CHandlingDataMgr><HandlingData><Item type=\"CHandlingData\"><handlingName>MYCAR</handlingName><fMass value=\"1500.0\"/></Item><Item type=\"CHandlingData\"><handlingName>MYBIKE</handlingName></Item></HandlingData></CHandlingDataMgr>"
        ),
        ["MYCAR", "MYBIKE"]
    );
    assert_eq!(
        names("CARCOLS_FILE", "<CVehicleModelInfoVarGlobal><Kits><Item><kitName>1000_mycar_modkit</kitName></Item></Kits></CVehicleModelInfoVarGlobal>"),
        ["1000_mycar_modkit"]
    );
    assert_eq!(
        names("VEHICLE_VARIATION_FILE", "<CVehicleModelInfoVariation><variationData><Item><modelName>mycar</modelName><colors/></Item></variationData></CVehicleModelInfoVariation>"),
        ["mycar"]
    );
    // Ammo names are skipped; duplicates collapse.
    assert_eq!(
        names("WEAPONINFO_FILE", "<CWeaponInfoBlob><Infos><Item><Infos><Item type=\"CAmmoInfo\"><Name>AMMO_X</Name></Item></Infos><Infos><Item type=\"CWeaponInfo\"><Name>WEAPON_MYGUN</Name></Item><Item><Name>WEAPON_MYGUN</Name></Item></Infos></Item></Infos></CWeaponInfoBlob>"),
        ["WEAPON_MYGUN"]
    );
    assert!(sum("HANDLING_FILE", "not xml").unwrap().names.is_empty());
    assert!(sum("AUDIO_GAMEDATA", "<a/>").is_none());

    let pack = unique_temp_dir("datatypes");
    write(
        &pack,
        "fxmanifest.lua",
        "fx_version 'cerulean'\nfiles { 'data/*.meta' }\ndata_file 'HANDLING_FILE' 'data/handling.meta'\ndata_file 'WEAPONINFO_FILE' 'data/weapons.meta'\ndata_file 'CARCOLS_FILE' 'data/carcols.meta'\ndata_file 'VEHICLE_VARIATION_FILE' 'data/carvariations.meta'\n",
    );
    write(&pack, "data/handling.meta", "<CHandlingDataMgr><handlingName>MYCAR</handlingName></CHandlingDataMgr>");
    write(&pack, "data/weapons.meta", "<Item><Name>WEAPON_MYGUN</Name></Item>");
    write(&pack, "data/carcols.meta", "<Kits><Item><kitName>k1</kitName></Item></Kits>");
    write(&pack, "data/carvariations.meta", "<Item><modelName>mycar</modelName></Item>");
    let conv = convert_fxmanifest_dir(&pack, "my-data").unwrap();
    let notes = conv.notes.join("\n");
    for needle in [
        "1 handling entries parsed (MYCAR); applied: no",
        "1 weapon entries parsed (WEAPON_MYGUN); applied: no",
        "1 kit entries parsed (k1); applied: no",
        "1 variation entries parsed (mycar); applied: no",
    ] {
        assert!(notes.contains(needle), "missing {needle} in {notes}");
    }
    let _ = fs::remove_dir_all(pack);
}

#[test]
fn polyzone_imports_load_the_stand_in() {
    let root = unique_temp_dir("polyzone");
    write(
        &root,
        "fxmanifest.lua",
        r#"
fx_version 'cerulean'
game 'gta5'
client_scripts { '@PolyZone/client.lua', '@PolyZone/BoxZone.lua', 'client.lua' }
dependency 'PolyZone'
"#,
    );
    write(&root, "client.lua", "print('zones')");
    let conv = convert_fxmanifest_dir(&root, "zones").unwrap();
    let m = &conv.manifest;
    assert!(
        m.imports
            .client
            .contains(&"@americasm-polyzone/client.lua".to_owned()),
        "{:?}",
        m.imports.client
    );
    assert!(
        m.imports
            .client
            .contains(&"@americasm-polyzone/BoxZone.lua".to_owned())
    );
    assert!(
        m.resource
            .dependencies
            .iter()
            .any(|d| d.name == "americasm-polyzone")
    );
}

#[test]
fn qbx_core_imports_load_the_framework_bridge() {
    let root = unique_temp_dir("qbx");
    write(
        &root,
        "fxmanifest.lua",
        r#"
fx_version 'cerulean'
game 'gta5'
shared_scripts { '@ox_lib/init.lua', '@qbx_core/modules/lib.lua' }
client_scripts { '@qbx_core/modules/playerdata.lua', 'client.lua' }
server_scripts { 'server.lua' }
dependencies { 'ox_lib', 'qbx_core' }
"#,
    );
    write(&root, "client.lua", "print(QBX.PlayerData.job)");
    write(&root, "server.lua", "local p = exports.qbx_core:GetPlayer(source)");
    let conv = convert_fxmanifest_dir(&root, "qbxjob").unwrap();
    let m = &conv.manifest;
    let framework = "@americasm-compat-framework/shared/framework.lua".to_owned();
    assert_eq!(
        m.imports.shared.iter().filter(|i| **i == framework).count(),
        1,
        "{:?}",
        m.imports.shared
    );
    assert!(m.imports.client.contains(&framework), "{:?}", m.imports.client);
    assert!(
        m.resource
            .dependencies
            .iter()
            .any(|d| d.name == "americasm-compat-framework")
    );
    assert!(!m.resource.dependencies.iter().any(|d| d.name == "qbx_core"));
}

#[test]
fn csharp_client_assemblies_are_left_out_and_server_ones_kept() {
    let root = unique_temp_dir("cfxdll");
    write(
        &root,
        "fxmanifest.lua",
        r#"
fx_version 'cerulean'
game 'gta5'
client_script 'Shop.Client.net.dll'
server_script 'Shop.Server.net.dll'
"#,
    );
    write(&root, "Shop.Client.net.dll", "");
    write(&root, "Shop.Server.net.dll", "");
    let conv = convert_fxmanifest_dir(&root, "cfxshop").unwrap();
    let m = &conv.manifest;
    assert!(m.scripts.client.is_empty(), "{:?}", m.scripts.client);
    assert_eq!(m.scripts.server, vec!["Shop.Server.net.dll".to_owned()]);
    assert!(conv.notes.iter().any(|n| n.contains("C# client script")), "{:?}", conv.notes);
}
