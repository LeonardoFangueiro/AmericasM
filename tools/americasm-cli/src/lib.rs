//! Library interface for `americasm-cli` (`new`, `validate`, `test`, `docgen`, `sig-verify`, `asset-check`, `dev`, `stress`).

#![forbid(unsafe_code)]

pub mod asset_check;
pub mod compat_report;
pub mod conflicts;
pub mod dev;
pub mod doctor;
pub mod harness;
pub mod i18n;
pub mod import_fivem;
pub mod parity;
pub mod scaffold;
pub mod sig_verify;
pub mod stress;
pub mod swarm;
pub mod validate;
pub mod workbench;

pub use americasm_api_docgen::{DocgenReport, generate_docs};
pub use asset_check::{AssetCheckFileOutcome, AssetCheckReport, check_assets};
pub use compat_report::{
    CallState, CalledName, CorpusFixture, CorpusResource, CorpusScore, KnownGlobals, MissingCall,
    ResourceCompat, analyse_resource, find_compat_dir, load_named_natives, probe_known_globals,
};
pub use conflicts::{
    CONFLICT_REPORT_SCHEMA_VERSION, ConflictDetectorConfig, ConflictDiagnostic, ConflictExitCode,
    ConflictKind, ConflictOwner, ConflictReport, ConflictSeverity, ConflictSide,
    ConflictsCliOptions, SharedEventSummary, evaluate_conflicts_exit_code, run_conflicts_check,
};
pub use dev::{
    DEFAULT_DEV_POLL_INTERVAL_MS, DevWatchConfig, DevWatchReport, DirectorySnapshot, FileStamp,
    read_admin_token, resolve_resource_name, run_dev_watch, trigger_resource_restart,
    wait_for_directory_change,
};
pub use doctor::{Finding, Severity, has_errors, run_doctor};
pub use harness::{TestRunReport, TickProfile, run_resource_tests, run_resource_tests_profiled};
pub use i18n::{
    I18nCheckSummary, format_extraction_json, resolve_i18n_resource_name, run_i18n_check,
    run_i18n_extract, run_i18n_template,
};
pub use import_fivem::{ImportFivemReport, ImportOutcome, ImportedResource, import_fivem};
pub use scaffold::{ScaffoldReport, TemplateKind, scaffold_resource};
pub use sig_verify::{SigCheckOutcome, SigVerifyReport, verify_profile_against_pe_bytes, verify_signatures};
pub use stress::{
    DEFAULT_DISCONTINUITY_THRESHOLD_M, DEFAULT_SNAPBACK_THRESHOLD_M, DEFAULT_STRESS_ADDR,
    DEFAULT_STRESS_CLIENTS, DEFAULT_STRESS_DURATION_SECS, DEFAULT_STRESS_RAMP_MS,
    DEFAULT_STRESS_TICK_HZ, RttPercentiles, SnapshotMotionTracker, StressConfig, StressReport,
    circular_motion_state, compute_rtt_percentiles, run_stress_test,
};
pub use swarm::{NetMix, Place, SwarmConfig, SwarmReport, default_places, load_places, run_swarm};
pub use validate::{ValidationReport, lint_flat_industrial_css, validate_path};
pub use workbench::{
    DEFAULT_WORKBENCH_POLL_MS, DEFAULT_WORKBENCH_PORT, WORKBENCH_CSS, WORKBENCH_HTML,
    WORKBENCH_JS, WORKBENCH_PROBE_JS, WORKBENCH_SHELL_CSP, WORKBENCH_SVG_PREVIEW_CSP,
    WorkbenchConfig, WorkbenchRunReport, WorkbenchServerHandle, build_configured_session,
    run_workbench, run_workbench_until, workbench_frame_preview_csp,
};
