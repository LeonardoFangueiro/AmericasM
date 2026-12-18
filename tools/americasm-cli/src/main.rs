//! Developer CLI binary for AmericasM (`new`, `validate`, `test`, `docgen`, `sig-verify`, `asset-check`, `dev`, `stress`).

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;

use americasm_cli::{
    ConflictsCliOptions, DEFAULT_DEV_POLL_INTERVAL_MS, DEFAULT_DISCONTINUITY_THRESHOLD_M,
    DEFAULT_SNAPBACK_THRESHOLD_M, DEFAULT_STRESS_ADDR, DEFAULT_STRESS_CLIENTS,
    DEFAULT_STRESS_DURATION_SECS, DEFAULT_STRESS_RAMP_MS, DEFAULT_STRESS_TICK_HZ,
    DEFAULT_WORKBENCH_POLL_MS, DEFAULT_WORKBENCH_PORT, DevWatchConfig, ImportOutcome, NetMix, StressConfig, SwarmConfig, load_places, run_swarm,
    TemplateKind, WorkbenchConfig, check_assets, evaluate_conflicts_exit_code,
    format_extraction_json, generate_docs, import_fivem, run_conflicts_check, run_dev_watch,
    run_i18n_check, run_i18n_extract, run_i18n_template, run_resource_tests_profiled, run_stress_test,
    run_workbench, scaffold_resource, validate_path, verify_signatures,
};
use americasm_nui::workbench::{DEFAULT_TIMEOUT_MS, LatencyConfig, ViewportConfig, ViewportPreset};
use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "americasm-cli",
    about = "AmericasM V2.0 developer CLI toolkit (scaffold, validate, headless test, docgen, AOB sig-verify)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Scaffold a new api_version = 2 resource with Flat Industrial strict-CSP NUI and smoke tests.
    New {
        /// Canonical resource name (e.g. "my-coffee-shop").
        name: String,
        /// Resource template kind.
        #[arg(long, value_enum, default_value_t = TemplateKind::Basic)]
        template: TemplateKind,
        /// Parent directory where the new resource folder will be created.
        #[arg(long, default_value = "resources")]
        out_dir: PathBuf,
    },
    /// Validate a single resource directory or a resources collection directory.
    Validate {
        /// Path to a resource directory or collection directory.
        path: PathBuf,
        /// Optional additional resources directory used to resolve external dependencies & @dep imports.
        #[arg(long)]
        resources_dir: Option<PathBuf>,
        /// Emit machine-readable JSON output (same exit codes as text mode).
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Detect resource conflicts (commands, keybinds, callbacks, exports, deps, names, NUI) with CI exit codes.
    Conflicts {
        /// Path to a resource directory or collection directory.
        path: PathBuf,
        /// Optional additional resources directory used to resolve external dependencies & exports.
        #[arg(long)]
        resources_dir: Option<PathBuf>,
        /// Emit machine-readable JSON output.
        #[arg(long, default_value_t = false)]
        json: bool,
        /// Return non-zero exit code (3) if dynamically unresolved (UNKNOWN) registrations are found.
        #[arg(long, default_value_t = false)]
        strict_unknown: bool,
        /// Return non-zero exit code (3) if warning diagnostics are found.
        #[arg(long, default_value_t = false)]
        fail_on_warnings: bool,
        /// Include legitimate multi-resource shared event listeners in human-readable output.
        #[arg(long, default_value_t = false)]
        include_shared_events: bool,
    },
    /// Initialize a server directory with a starter template (`freeroam` or `roleplay`).
    Init {
        /// Server starter template (`freeroam` or `roleplay`).
        #[arg(
            long,
            value_enum,
            default_value_t = americasm_cli::scaffold::ServerTemplateKind::Freeroam
        )]
        template: americasm_cli::scaffold::ServerTemplateKind,
        /// Target server directory to initialize (defaults to current directory).
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// Overwrite an existing server.toml in the target directory.
        #[arg(long, default_value_t = false)]
        force: bool,
    },
    /// Server setup and resource health checks (UDP port, resources, database, firewall hint).
    Doctor {
        /// Server directory (defaults to current directory).
        #[arg(default_value = ".")]
        server_dir: PathBuf,
        /// Print a machine-readable JSON report on stdout (exit code unchanged).
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Convert FiveM-style fxmanifest.lua / __resource.lua resources into resource.toml.
    ImportFivem {
        /// A resource folder, or a resources folder (`[category]` folders are scanned too).
        path: PathBuf,
        /// Regenerate resource.toml files that this command generated earlier.
        #[arg(long, default_value_t = false)]
        force: bool,
        /// Print the generated resource.toml files instead of writing them.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Also report, per resource, the share of called natives this runtime offers and the
        /// missing ones (client and server Lua VMs probed with the compat layer loaded).
        #[arg(long, default_value_t = false)]
        report: bool,
        /// The compat layer resource folder for --report (found next to <path> or in
        /// ./resources when omitted).
        #[arg(long)]
        compat: Option<PathBuf>,
        /// With --report: print only a JSON report (every called name, mapped/raw/missing).
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Sign a resource folder for servers with `require_signed_resources = true`
    /// (writes resource.toml.sig.json covering every file in the folder).
    SignResource {
        /// The resource folder to sign (the one holding resource.toml).
        path: PathBuf,
        /// Ed25519 key file from `americasm-sign keygen --out <file>`.
        #[arg(long)]
        key: PathBuf,
        /// Version recorded in the signature; defaults to [resource] version.
        #[arg(long)]
        version: Option<String>,
    },
    /// Run headless Server + Client Lua resource tests checking budgets and zero handle leaks.
    Test {
        /// Path to a target resource directory (or a resources folder with --profile / --budget-ms).
        path: PathBuf,
        /// Optional resources directory containing dependencies (e.g. americasm-lib).
        #[arg(long)]
        resources_dir: Option<PathBuf>,
        /// Profile idle tick cost over N ticks (defaults to 600 when passed without a value).
        #[arg(
            long,
            num_args = 0..=1,
            default_missing_value = "600",
            value_name = "TICKS"
        )]
        profile: Option<u32>,
        /// Fail with non-zero exit code if any resource's idle mean tick cost exceeds this budget in ms
        /// (per-resource override via `[profile] idle_budget_ms` in resource.toml).
        #[arg(long)]
        budget_ms: Option<f64>,
        /// Emit machine-readable JSON output for idle profile / budget gate runs.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Generate AMERICASM_LUA_API.md and americasm_natives.lua (+ legacy CTA aliases) from bindings & [exports].
    Docgen {
        /// Output directory for generated docs and LuaLS stubs.
        #[arg(long, default_value = "docs/generated")]
        out_dir: PathBuf,
        /// Optional resources directory scanned for [exports] blocks.
        #[arg(long)]
        resources_dir: Option<PathBuf>,
    },
    /// Verify every [[signatures]] entry in an AOB TOML profile against a PE binary's .text section.
    SigVerify {
        /// Path to the target PE binary (.exe / .dll).
        #[arg(long)]
        pe: PathBuf,
        /// Path to the AOB signature profile TOML file.
        #[arg(long)]
        toml: PathBuf,
    },
    /// Validate streamable assets (DDS/OGG/WAV headers, forbidden shaders/PE smuggling, VRAM budget).
    AssetCheck {
        /// Path to a resource directory, stream/ directory, or single asset file.
        path: PathBuf,
        /// Maximum cumulative streaming VRAM budget in MiB (defaults to 256 MiB).
        #[arg(long)]
        max_vram_mb: Option<u64>,
        /// Print a machine-readable JSON report on stdout (exit code unchanged).
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Watch a local resource directory (<150ms detection) and trigger zero-reconnect hot-reload via Admin REST.
    Dev {
        /// Path to the resource directory to watch.
        resource_dir: PathBuf,
        /// Server Admin REST base URL (e.g. http://127.0.0.1:40120).
        #[arg(long, default_value = "http://127.0.0.1:40120")]
        server: String,
        /// Path to the file containing the Admin REST Bearer token.
        #[arg(long)]
        token_file: PathBuf,
        /// Trigger a single deterministic POST /v1/resource/restart and exit.
        #[arg(long, default_value_t = false)]
        once: bool,
    },
    /// Resource translation toolkit for resource authors (`check`, `extract`, `template`).
    I18n {
        #[command(subcommand)]
        action: I18nAction,
    },
    /// Spawn N independent encrypted LMP2/LMP3 UDP clients to verify throughput, RTT, and zero rubber-banding.
    Stress {
        /// Target server UDP address (`host:port`).
        #[arg(long, default_value = DEFAULT_STRESS_ADDR)]
        addr: String,
        /// Number of simultaneous independent encrypted clients.
        #[arg(long, default_value_t = DEFAULT_STRESS_CLIENTS)]
        clients: usize,
        /// Steady-state measurement duration in seconds (after all clients connect).
        #[arg(long, default_value_t = DEFAULT_STRESS_DURATION_SECS)]
        duration: u64,
        /// Movement send rate per client in Hz (5..=120).
        #[arg(long, default_value_t = DEFAULT_STRESS_TICK_HZ)]
        tick_hz: u16,
        /// Handshake stagger interval in ms after initial burst of 5 clients.
        #[arg(long, default_value_t = DEFAULT_STRESS_RAMP_MS)]
        ramp_ms: u64,
        /// Backward direction reversal (rubber-banding) threshold in meters.
        #[arg(long, default_value_t = DEFAULT_SNAPBACK_THRESHOLD_M)]
        snapback_threshold_m: f32,
        /// Single-step position discontinuity threshold in meters.
        #[arg(long, default_value_t = DEFAULT_DISCONTINUITY_THRESHOLD_M)]
        discontinuity_threshold_m: f32,
        /// Emit only the compact JSON summary line (omit the human-readable table).
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Simulate many realistic players (walk, drive, fight, voice, chat, churn, real network
    /// conditions) and measure what they would see: lag, stutter, rubber-banding, visibility.
    Swarm {
        /// Target server UDP address (`host:port`).
        #[arg(long, default_value = "127.0.0.1:30120")]
        addr: String,
        /// Number of simulated players.
        #[arg(long, default_value_t = 64)]
        players: usize,
        /// Seconds measured after the last player joined.
        #[arg(long, default_value_t = 60)]
        duration: u64,
        /// Players that start joining per second.
        #[arg(long, default_value_t = 20.0)]
        join_rate: f32,
        /// Movement send rate per player in Hz.
        #[arg(long, default_value_t = 25)]
        tick_hz: u16,
        /// Network conditions: `lan`, `realistic` (fibre/cable/wifi/mobile mix) or `bad`.
        #[arg(long, default_value = "realistic")]
        net: String,
        /// Places CSV (`label,x,y,z,weight,radius_m`); default: the bundled harbor town spots.
        #[arg(long)]
        places: Option<PathBuf>,
        /// Area for players not at a place: `min_x,min_y,max_x,max_y`.
        #[arg(long)]
        bounds: Option<String>,
        /// Share of players gathered around places (0..1); the rest spread over the area.
        #[arg(long, default_value_t = 0.5)]
        hotspot_share: f32,
        /// Percent of players that leave per minute (half come back later).
        #[arg(long, default_value_t = 3.0)]
        churn: f32,
        /// Share of players who talk on proximity voice now and then.
        #[arg(long, default_value_t = 0.25)]
        voice_share: f32,
        /// Mean seconds between chat lines per player (0 = off).
        #[arg(long, default_value_t = 120.0)]
        chat_mean_secs: f32,
        /// Driver threads (0 = one per CPU core).
        #[arg(long, default_value_t = 0)]
        threads: usize,
        /// Use one shared source IP even on loopback (tests per-IP limits).
        #[arg(long, default_value_t = false)]
        shared_ip: bool,
        /// Random seed (same seed = same players and paths).
        #[arg(long, default_value_t = 1)]
        seed: u64,
        /// Write a per-second timeline CSV here.
        #[arg(long)]
        timeline: Option<PathBuf>,
        /// Write the summary JSON here.
        #[arg(long)]
        summary: Option<PathBuf>,
        /// Chaos storms in the measured window (mass drop + reconnect, voice storm, rejoin storm).
        #[arg(long, default_value_t = false)]
        chaos: bool,
        /// Behaviour mix as weights `walker,runner,driver,afk,fighter` (default 35,15,30,10,10).
        #[arg(long)]
        roles: Option<String>,
        /// This many players cheat (teleport, speed hack, chat spam) to test the anticheat.
        #[arg(long, default_value_t = 0)]
        cheaters: usize,
    },
    /// Launch the Visual NUI Workbench to preview and test a resource's NUI without starting the game.
    Workbench {
        /// Path to the resource directory containing resource.toml and [nui] assets.
        resource: PathBuf,
        /// Loopback HTTP port for the Workbench UI (127.0.0.1:<port>).
        #[arg(long, default_value_t = DEFAULT_WORKBENCH_PORT)]
        port: u16,
        /// Viewport preset (720p, 1080p, 1440p, 4k, 21:9, 21:9-fhd, 32:9, or WxH).
        #[arg(long, default_value = "1080p")]
        viewport: String,
        /// Viewport DPI scale factor (0.5..=4.0).
        #[arg(long, default_value_t = 1.0)]
        dpi: f32,
        /// Default simulated callback round-trip latency in milliseconds.
        #[arg(long, default_value_t = 0)]
        latency_ms: u64,
        /// Simulated callback timeout threshold in milliseconds.
        #[arg(long, default_value_t = DEFAULT_TIMEOUT_MS)]
        timeout_ms: u64,
        /// Deterministic simulated callback latency jitter in milliseconds.
        #[arg(long, default_value_t = 0)]
        jitter_ms: u64,
        /// Optional path to a JSON file containing mock callback rules.
        #[arg(long)]
        mock_file: Option<PathBuf>,
        /// Optional initial SendNUIMessage JSON payload(s) to send on startup.
        #[arg(long = "send")]
        send: Vec<String>,
        /// File-change live-reload poll interval in milliseconds.
        #[arg(long, default_value_t = DEFAULT_WORKBENCH_POLL_MS)]
        poll_ms: u64,
        /// Disable automatic file-change live reload watcher.
        #[arg(long, default_value_t = false)]
        no_watch: bool,
        /// Audit/simulate once and exit immediately without starting the HTTP server.
        #[arg(long, default_value_t = false)]
        once: bool,
        /// Fail with non-zero exit code in --once mode if any NUI asset violates strict CSP.
        #[arg(long, default_value_t = false)]
        strict_csp: bool,
        /// Emit full JSON state snapshot in --once mode.
        #[arg(long, default_value_t = false)]
        json: bool,
        /// Optional Win32 parent HWND to attach live WebView2 directly.
        #[arg(long)]
        webview2_hwnd: Option<usize>,
        /// Optional isolated WebView2 user-data folder when attaching live WebView2.
        #[arg(long)]
        profile_dir: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum I18nAction {
    /// Validate translation catalogs, placeholders, missing keys, and unused keys.
    Check {
        /// Resource directory or resources collection directory.
        path: PathBuf,
        /// Base/source locale tag (default: "en").
        #[arg(long, default_value = "en")]
        base: String,
        /// Treat warnings (unused keys, empty translations, dynamic sites) as errors.
        #[arg(long, default_value_t = false)]
        strict: bool,
        /// Emit compact JSON output.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Statically extract translation keys and source file:line references from Lua/JS files.
    Extract {
        /// Resource directory to scan.
        path: PathBuf,
        /// Optional output JSON file path (prints to stdout when omitted).
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Generate an annotated translator template (or flat catalog) for a target locale.
    Template {
        /// Resource directory.
        path: PathBuf,
        /// Target BCP-47 locale tag (e.g. "pt-BR", "es", "fr").
        #[arg(long)]
        lang: String,
        /// Base/source locale tag (default: "en").
        #[arg(long, default_value = "en")]
        base: String,
        /// Emit a flat runtime-ready locales/<lang>.json instead of annotated translator metadata.
        #[arg(long, default_value_t = false)]
        flat: bool,
        /// Optional output file path (prints to stdout when omitted).
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Commands::New {
            name,
            template,
            out_dir,
        } => match scaffold_resource(&name, template, &out_dir) {
            Ok(report) => {
                println!(
                    "Scaffolded '{}' (template={}) in {} ({} files created)",
                    report.name,
                    report.template.as_str(),
                    report.root_dir.display(),
                    report.created_files.len()
                );
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::Init {
            template,
            dir,
            force,
        } => match americasm_cli::scaffold::init_server_dir(&dir, template, force) {
            Ok(report) => {
                println!(
                    "Initialized {} server in {} ({} file(s) written)",
                    report.template.as_str(),
                    report.target_dir.display(),
                    report.created_files.len()
                );
                for f in &report.created_files {
                    println!("  wrote {}", f.display());
                }
                println!("Next: copy 'resources/' next to server.toml and run americasm-server.");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::Doctor { server_dir, json } => {
            let checks = americasm_cli::doctor::run_server_doctor(&server_dir);
            if json {
                println!("{}", americasm_cli::doctor::checks_to_json(&checks));
            } else {
                for c in &checks {
                    println!("{c}");
                }
            }
            if americasm_cli::doctor::checks_have_failures(&checks) {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Commands::Conflicts {
            path,
            resources_dir,
            json,
            strict_unknown,
            fail_on_warnings,
            include_shared_events,
        } => {
            let opts = ConflictsCliOptions {
                resources_dir,
                json,
                strict_unknown,
                fail_on_warnings,
                include_shared_events,
            };
            match run_conflicts_check(&path, opts.resources_dir.as_deref()) {
                Ok(report) => {
                    if opts.json {
                        println!("{}", report.to_json());
                    } else {
                        print!("{}", report.format_human(opts.include_shared_events));
                    }
                    let code = evaluate_conflicts_exit_code(&report, &opts);
                    ExitCode::from(code.as_u8())
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::from(americasm_cli::ConflictExitCode::OperationalError.as_u8())
                }
            }
        }
        Commands::Validate {
            path,
            resources_dir,
            json,
        } => match validate_path(&path, resources_dir.as_deref()) {
            Ok(report) if json => {
                println!("{}", report.to_json());
                if report.is_ok() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Ok(report) => {
                for warning in &report.warnings {
                    eprintln!("WARN: {warning}");
                }
                if report.is_ok() {
                    println!(
                        "PASS: validated {} resource(s), {} Lua file(s), {} NUI file(s) with 0 errors",
                        report.resources_checked, report.lua_files_checked, report.nui_files_checked
                    );
                    ExitCode::SUCCESS
                } else {
                    eprintln!(
                        "FAIL: {} error(s) across {} resource(s):",
                        report.errors.len(),
                        report.resources_checked
                    );
                    for err in &report.errors {
                        eprintln!("  - {err}");
                    }
                    ExitCode::FAILURE
                }
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::ImportFivem {
            path,
            force,
            dry_run,
            report: want_report,
            compat,
            json,
        } => match import_fivem(&path, force, dry_run) {
            Ok(report) if want_report && json => {
                print_compat_report_json(&report, &path, compat.as_deref())
            }
            Ok(report) => {
                if want_report {
                    print_compat_report(&report, &path, compat.as_deref());
                }
                for res in &report.resources {
                    match &res.outcome {
                        ImportOutcome::Converted { notes } => {
                            println!("CONVERTED {} ({})", res.name, res.dir.display());
                            for note in notes {
                                println!("  note: {note}");
                            }
                            if dry_run && let Some(text) = &res.toml {
                                println!("----- {}/resource.toml -----\n{text}", res.name);
                            }
                        }
                        ImportOutcome::Skipped { reason } => {
                            println!("SKIPPED   {} ({reason})", res.name);
                        }
                        ImportOutcome::Failed { error } => {
                            eprintln!("FAILED    {}: {error}", res.name);
                        }
                    }
                }
                println!(
                    "{} converted, {} failed, {} total",
                    report.converted(),
                    report.failed(),
                    report.resources.len()
                );
                if report.failed() == 0 {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::SignResource { path, key, version } => match sign_resource(&path, &key, version) {
            Ok(msg) => {
                println!("{msg}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::Test {
            path,
            resources_dir,
            profile,
            budget_ms,
            json,
        } => {
            let is_budget_or_folder_profile = budget_ms.is_some()
                || (profile.is_some() && (json || !path.join("resource.toml").is_file()));
            if is_budget_or_folder_profile {
                let cfg = americasm_cli::harness::profile_budget::ProfileBudgetConfig {
                    idle_ticks: profile.unwrap_or(
                        americasm_cli::harness::profile_budget::DEFAULT_IDLE_TICKS,
                    ),
                    default_budget_ms: budget_ms,
                    ..Default::default()
                };
                match americasm_cli::harness::profile_budget::run_idle_profile_budget(
                    &path,
                    resources_dir.as_deref(),
                    &cfg,
                ) {
                    Ok(report) => {
                        if json {
                            println!("{}", report.to_json());
                        } else {
                            print!("{}", report.format_table());
                        }
                        if report.passed() {
                            ExitCode::SUCCESS
                        } else {
                            ExitCode::FAILURE
                        }
                    }
                    Err(err) => {
                        eprintln!("FAIL: {err}");
                        ExitCode::FAILURE
                    }
                }
            } else {
                match run_resource_tests_profiled(
                    &path,
                    resources_dir.as_deref(),
                    profile.unwrap_or(0),
                ) {
                    Ok(report) => {
                        for p in &report.profile {
                            println!(
                                "PROFILE {:<6} {:<34} idle avg={:>8.1}us max={:>6}us warnings={} mem={}KiB",
                                p.side,
                                p.resource,
                                p.idle_avg_us,
                                p.idle_max_us,
                                p.warnings,
                                p.memory_bytes / 1024
                            );
                        }
                        println!(
                            "PASS: '{}' ({} test file(s), {} ticks, loaded=[{}], leaks=0/0)",
                            report.target_resource,
                            report.test_files_executed,
                            report.ticks_executed,
                            report.loaded_resources.join(", ")
                        );
                        ExitCode::SUCCESS
                    }
                    Err(err) => {
                        eprintln!("FAIL: {err}");
                        ExitCode::FAILURE
                    }
                }
            }
        }
        Commands::Docgen {
            out_dir,
            resources_dir,
        } => {
            let default_res = PathBuf::from("resources");
            let scan_dir = match resources_dir.as_deref() {
                Some(d) => Some(d),
                None if default_res.is_dir() => Some(default_res.as_path()),
                None => None,
            };
            match generate_docs(&out_dir, scan_dir) {
                Ok(report) => {
                    println!(
                        "Generated {} file(s) in {} ({} bindings, {} resources, {} exports)",
                        report.written_files.len(),
                        out_dir.display(),
                        report.binding_count,
                        report.resource_count,
                        report.export_count
                    );
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::SigVerify { pe, toml } => match verify_signatures(&pe, &toml) {
            Ok(report) => {
                println!(
                    "Profile '{}' (.text RVA=0x{:x}, size={} bytes): {}/{} verified",
                    report.profile_name,
                    report.text_rva,
                    report.text_size,
                    report.passed_count(),
                    report.outcomes.len()
                );
                for outcome in &report.outcomes {
                    match &outcome.status {
                        Ok(rva) => println!("  [PASS] {:<40} -> 0x{:08x}", outcome.name, rva),
                        Err(reason) => eprintln!("  [FAIL] {:<40} -> {reason}", outcome.name),
                    }
                }
                if report.all_passed() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::AssetCheck {
            path,
            max_vram_mb,
            json,
        } => match check_assets(&path, max_vram_mb) {
            Ok(report) if json => {
                println!("{}", report.to_json());
                if report.all_passed() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Ok(report) => {
                println!(
                    "Asset check '{}' ({}): {}/{} passed, total estimated VRAM = {:.2} MiB / {} MiB",
                    report.resource_name,
                    report.scan_root.display(),
                    report.passed_count(),
                    report.outcomes.len(),
                    report.total_vram_mb(),
                    report.max_vram_mb
                );
                for outcome in &report.outcomes {
                    match &outcome.status {
                        Ok(_) => {
                            let vram_mb = (outcome.estimated_vram_bytes as f64) / (1024.0 * 1024.0);
                            println!("  [PASS] {:<48} ({:.2} MiB)", outcome.virtual_path, vram_mb);
                        }
                        Err(reason) => {
                            eprintln!("  [FAIL] {:<48} -> {reason}", outcome.virtual_path);
                        }
                    }
                }
                if report.all_passed() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::Dev {
            resource_dir,
            server,
            token_file,
            once,
        } => {
            let cfg = DevWatchConfig {
                resource_dir,
                server_url: server,
                token_file,
                poll_interval_ms: DEFAULT_DEV_POLL_INTERVAL_MS,
                once,
            };
            match run_dev_watch(&cfg) {
                Ok(report) => {
                    println!(
                        "PASS: '{}' restarted ({} file(s) tracked, HTTP {})",
                        report.resource_name, report.files_tracked, report.last_status_code
                    );
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::Stress {
            addr,
            clients,
            duration,
            tick_hz,
            ramp_ms,
            snapback_threshold_m,
            discontinuity_threshold_m,
            json,
        } => {
            let cfg = StressConfig {
                addr,
                clients,
                duration_secs: duration,
                tick_hz,
                ramp_ms,
                snapback_threshold_m,
                discontinuity_threshold_m,
                ..StressConfig::default()
            };
            match run_stress_test(&cfg) {
                Ok(report) => {
                    if json {
                        println!("{}", report.to_json());
                    } else {
                        print!("{}", report.format_table());
                        println!("JSON: {}", report.to_json());
                    }
                    if report.passed() {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::FAILURE
                    }
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::Swarm {
            addr,
            players,
            duration,
            join_rate,
            tick_hz,
            net,
            places,
            bounds,
            hotspot_share,
            churn,
            voice_share,
            chat_mean_secs,
            threads,
            shared_ip,
            seed,
            timeline,
            summary,
            chaos,
            roles,
            cheaters,
        } => {
            let Some(net_mix) = NetMix::parse(&net) else {
                eprintln!("error: --net must be lan, realistic or bad");
                return ExitCode::FAILURE;
            };
            let mut cfg = SwarmConfig {
                addr,
                players,
                duration_secs: duration,
                join_rate,
                tick_hz,
                net_mix,
                hotspot_share: hotspot_share.clamp(0.0, 1.0),
                churn_pct_per_min: churn,
                voice_share: voice_share.clamp(0.0, 1.0),
                chat_mean_secs,
                threads,
                spread_source_ips: !shared_ip,
                seed,
                timeline_csv: timeline,
                summary_json: summary,
                chaos,
                cheaters: cheaters.min(players),
                ..SwarmConfig::default()
            };
            if let Some(r) = roles {
                let v: Vec<f32> = r.split(',').filter_map(|x| x.trim().parse().ok()).collect();
                if v.len() != 5 || v.iter().any(|w| *w < 0.0) || v.iter().sum::<f32>() <= 0.0 {
                    eprintln!("error: --roles must be 5 weights walker,runner,driver,afk,fighter");
                    return ExitCode::FAILURE;
                }
                cfg.role_mix = [v[0], v[1], v[2], v[3], v[4]];
            }
            if let Some(path) = places {
                match load_places(&path) {
                    Ok(p) => cfg.places = p,
                    Err(e) => {
                        eprintln!("error: {e}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            if let Some(b) = bounds {
                let v: Vec<f32> = b.split(',').filter_map(|x| x.trim().parse().ok()).collect();
                if v.len() != 4 || v[0] >= v[2] || v[1] >= v[3] {
                    eprintln!("error: --bounds must be min_x,min_y,max_x,max_y");
                    return ExitCode::FAILURE;
                }
                cfg.map_bounds = [v[0], v[1], v[2], v[3]];
            }
            match run_swarm(&cfg) {
                Ok(report) => {
                    print!("{}", report.format_table());
                    println!("JSON: {}", report.to_json());
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::I18n { action } => match action {
            I18nAction::Check {
                path,
                base,
                strict,
                json,
            } => match run_i18n_check(&path, Some(&base)) {
                Ok(summary) => {
                    if json {
                        println!("{}", summary.to_json());
                    } else {
                        for rep in &summary.reports {
                            for diag in &rep.diagnostics {
                                println!("{diag}");
                            }
                        }
                        if summary.passed(strict) {
                            println!(
                                "PASS: checked {} resource(s) ({} error(s), {} warning(s))",
                                summary.reports.len(),
                                summary.total_errors(),
                                summary.total_warnings()
                            );
                        } else {
                            eprintln!(
                                "FAIL: checked {} resource(s) ({} error(s), {} warning(s))",
                                summary.reports.len(),
                                summary.total_errors(),
                                summary.total_warnings()
                            );
                        }
                    }
                    if summary.passed(strict) {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::FAILURE
                    }
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            },
            I18nAction::Extract { path, out } => match run_i18n_extract(&path) {
                Ok((res_name, report)) => {
                    let rendered = format_extraction_json(&res_name, &report);
                    if let Some(out_path) = out {
                        if let Some(parent) = out_path.parent()
                            && !parent.as_os_str().is_empty()
                            && let Err(err) = std::fs::create_dir_all(parent)
                        {
                            eprintln!("error: failed to create output directory: {err}");
                            return ExitCode::FAILURE;
                        }
                        if let Err(err) = std::fs::write(&out_path, &rendered) {
                            eprintln!("error: failed to write {}: {err}", out_path.display());
                            return ExitCode::FAILURE;
                        }
                        println!(
                            "Extracted {} key(s) from {} file(s) -> {}",
                            report.keys.len(),
                            report.files_scanned,
                            out_path.display()
                        );
                    } else {
                        print!("{rendered}");
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            },
            I18nAction::Template {
                path,
                lang,
                base,
                flat,
                out,
            } => match run_i18n_template(&path, &lang, Some(&base), flat, out.as_deref()) {
                Ok((tpl, rendered)) => {
                    if let Some(out_path) = out {
                        println!(
                            "Generated {} template ({} entries) -> {}",
                            tpl.target_locale,
                            tpl.entries.len(),
                            out_path.display()
                        );
                    } else {
                        print!("{rendered}");
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            },
        },
        Commands::Workbench {
            resource,
            port,
            viewport,
            dpi,
            latency_ms,
            timeout_ms,
            jitter_ms,
            mock_file,
            send,
            poll_ms,
            no_watch,
            once,
            strict_csp,
            json,
            webview2_hwnd,
            profile_dir,
        } => {
            let preset = match ViewportPreset::parse(&viewport) {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("error: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let viewport_cfg = match ViewportConfig::new(preset, dpi) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("error: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let cfg = WorkbenchConfig {
                resource_dir: resource,
                port,
                viewport: viewport_cfg,
                latency: LatencyConfig {
                    default_latency_ms: latency_ms,
                    default_timeout_ms: timeout_ms,
                    jitter_ms,
                },
                mock_file,
                initial_messages: send,
                poll_interval_ms: poll_ms,
                watch: !no_watch,
                once,
                json,
                strict_csp,
                webview2_hwnd,
                profile_dir,
            };
            match run_workbench(&cfg) {
                Ok(report) => {
                    if json {
                        println!("{}", report.snapshot_json);
                    } else {
                        print!("{}", report.summary_text);
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

fn sign_resource(
    dir: &std::path::Path,
    key: &std::path::Path,
    version: Option<String>,
) -> Result<String, String> {
    let manifest_text = std::fs::read_to_string(dir.join("resource.toml"))
        .map_err(|e| format!("cannot read {}: {e}", dir.join("resource.toml").display()))?;
    let manifest = americasm_resources::parse_resource_toml(&manifest_text)
        .map_err(|e| format!("invalid resource.toml: {e}"))?;
    let version = version.unwrap_or_else(|| manifest.resource.version.to_string());
    let signer = americasm_proto::PlayerIdentity::load(key)
        .map_err(|e| format!("cannot load key file {}: {e}", key.display()))?;
    let tree = americasm_resources::bundle_tree::compute_bundle_tree_manifest_bytes(dir)
        .map_err(|e| format!("cannot hash the resource folder: {e}"))?;
    let sig = americasm_proto::sign_asi_bytes(&tree, "resource.toml", &version, &signer)
        .map_err(|e| format!("signing failed: {e}"))?;
    let out = dir.join("resource.toml.sig.json");
    sig.save_json(&out)
        .map_err(|e| format!("cannot write {}: {e}", out.display()))?;
    Ok(format!(
        "SIGNED {} v{version} -> {}\npublic_key_hex={} (add it to resource_signing_pubkeys)",
        manifest.resource.name,
        out.display(),
        americasm_proto::encode_ed25519_pubkey_hex(&signer.verifying_key_bytes())
    ))
}

/// Prints `--report` for every resource the import looked at.
fn print_compat_report(
    report: &americasm_cli::ImportFivemReport,
    path: &std::path::Path,
    compat: Option<&std::path::Path>,
) {
    let compat_dir = americasm_cli::find_compat_dir(compat, path);
    let known = match americasm_cli::probe_known_globals(compat_dir.as_deref()) {
        Ok(k) => k,
        Err(err) => {
            eprintln!("report: could not probe the Lua runtime: {err}");
            return;
        }
    };
    match &compat_dir {
        Some(d) => println!(
            "REPORT natives checked against the Lua runtime + {}",
            d.display()
        ),
        None => println!(
            "REPORT natives checked against the Lua runtime only (compat layer folder not found; pass --compat <dir>)"
        ),
    }
    for res in &report.resources {
        let r = americasm_cli::analyse_resource(&res.dir, &known);
        if let Some(err) = &r.error {
            println!("  {}: not analysed ({err})", r.name);
            continue;
        }
        println!(
            "  {}: {}% ({} of {} called natives available, {} more as raw game natives, {} missing)",
            r.name,
            r.score(),
            r.known,
            r.called,
            r.raw,
            r.missing_count()
        );
        for m in r.missing.iter().take(25) {
            let what = if m.raw { "raw    " } else { "missing" };
            println!("    {what} {} [{}] x{}", m.name, m.side, m.calls);
        }
        if r.missing.len() > 25 {
            println!("    ... and {} more", r.missing.len() - 25);
        }
        for f in &r.unreadable {
            println!("    unreadable script {f}");
        }
    }
}

fn print_compat_report_json(
    report: &americasm_cli::ImportFivemReport,
    path: &std::path::Path,
    compat: Option<&std::path::Path>,
) -> ExitCode {
    let compat_dir = americasm_cli::find_compat_dir(compat, path);
    let known = match americasm_cli::probe_known_globals(compat_dir.as_deref()) {
        Ok(k) => k,
        Err(err) => {
            eprintln!("report: could not probe the Lua runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
    let resources: Vec<_> = report
        .resources
        .iter()
        .map(|res| americasm_cli::analyse_resource(&res.dir, &known).to_json())
        .collect();
    let out = serde_json::json!({
        "compat": compat_dir.map(|d| d.display().to_string()),
        "resources": resources,
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    ExitCode::SUCCESS
}
