//! AmericasM 2.0 launcher window: Direct2D + DirectWrite, Per-Monitor DPI v2, resizable,
//! animated, and painted entirely on the GPU without GDI child controls.

mod gfx;
mod pages;
mod ui;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use americasm_browser::{
    ApplicantStatusResponse, ApplicationAnswer, ApplicationFormSpec, ApplicationStatus,
    BrowserApplicationRecord, FormFieldType, MAX_ANSWER_LEN, MAX_DISPLAY_NAME_LEN, NONCE_BYTES,
    SignedApplicationStatusQuery, SignedApplicationSubmit, SignedApplicationWithdraw,
    SignedNotificationAck, WhitelistBrowserClient,
};
use americasm_installer::game_dir::{
    GameDirFile, inspect_game_dir_file, is_game_dir, set_game_dir_file,
};
use americasm_installer::hub::alerts::{
    AvailabilityAlertTracker, PendingJoinConfirmation, WindowsDesktopNotifier,
    availability_alerts_path_for_target, load_alert_config, save_alert_config,
};
use americasm_installer::hub::catalog::canonical_endpoint_key;
use americasm_installer::hub::language::{LANGUAGE_FILTERS, LanguageFilter};
use americasm_installer::hub::media::{
    MEDIA_FETCH_TIMEOUT, default_media_cache_dir, fetch_server_media_bytes,
    validate_discord_invite_url, validate_media_url, validate_website_url,
};
use americasm_installer::hub::news::{
    NewsFeed, default_news_cache_path, load_initial_news, start_news_refresh,
};
use americasm_installer::hub::preflight::{
    PreflightKind, PreflightReport, PreflightTone, start_preflight_check,
};
use americasm_installer::hub::refresh::{self, Update};
use americasm_installer::hub::server_detail::{ServerDetail, fetch_server_detail};
use americasm_installer::hub::trust::{
    DeltaDownloadPreview, LocalResourceCacheIndex, ServerAssetPreviewSource,
    parse_advertised_size_from_tags, resolve_resource_cache_dir,
};
use americasm_installer::prefetch::{
    PrefetchAssetSpec, PrefetchConfig, PrefetchProgress, PrefetchReport, prefetch_assets_parallel,
};
use americasm_proto::PlayerIdentity;
use americasm_installer::hub::{
    HubServerEntry, HubTab, filter_hub_servers, guard_installer_mp_write_path,
    known_servers_path_for_target, load_hub_servers, sanitize_direct_connect_addr,
    set_hub_server_favorite,
};
use americasm_installer::{
    AppDataLayout, UpdateChannel, read_update_channel, save_update_channel, auto_detect_install_dirs, backup_player_id, build_game_launch_spec_with_appdata,
    default_saved_path_file, export_redacted_crash_bundle, inspect_install,
    is_portable_mode_enabled, load_saved_install_path, player_id_key_path,
    read_appdata_launcher_config, read_launcher_config, read_player_id,
    resolve_active_appdata_for_target, resolve_effective_launch_settings,
    resolve_effective_launch_settings_with, restore_player_id, save_install_path,
    write_appdata_launcher_config, write_launcher_config,
};
use anyhow::Result;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, GetMonitorInfoW, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromWindow, PAINTSTRUCT, ScreenToClient,
};
use windows_sys::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GlobalLock, GlobalUnlock};
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForSystem, GetDpiForWindow};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
    VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F5, VK_HOME, VK_LEFT, VK_RETURN,
    VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CS_DBLCLKS, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, GWLP_USERDATA, GetClientRect, GetCursorPos, GetMessageW, GetWindowLongPtrW,
    HTCLIENT, IDC_ARROW, IDC_HAND, IDC_IBEAM, KillTimer, LoadCursorW, MINMAXINFO, MSG,
    PostMessageW, PostQuitMessage, RegisterClassExW, SPI_GETWORKAREA, SW_SHOW, SW_SHOWNORMAL,
    SWP_NOACTIVATE, SWP_NOZORDER, SetCursor, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    SystemParametersInfoW, TranslateMessage, WM_APP, WM_CHAR, WM_CLOSE, WM_CREATE, WM_DESTROY,
    WM_DPICHANGED, WM_ERASEBKGND, WM_GETMINMAXINFO, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCCREATE, WM_PAINT, WM_SETCURSOR, WM_SIZE,
    WM_TIMER, WNDCLASSEXW, WS_OVERLAPPEDWINDOW,
};

use self::gfx::{Gfx, ImageId, R};
use self::ui::{Anim, Id, TextBox};

const WM_APP_REFRESH: u32 = WM_APP + 40;
const WM_APP_NEWS: u32 = WM_APP + 41;
const WM_APP_PREFLIGHT: u32 = WM_APP + 42;
const WM_APP_MEDIA: u32 = WM_APP + 43;
const WM_APP_WHITELIST: u32 = WM_APP + 44;
const WM_APP_PREFETCH: u32 = WM_APP + 45;
const WM_APP_CACHE_SCAN: u32 = WM_APP + 46;
const WM_APP_SERVER_INFO: u32 = WM_APP + 47;
const WM_APP_BUG_REPORTS: u32 = WM_APP + 48;

const TIMER_CARET: usize = 3102;
const TIMER_TOAST: usize = 3103;
const TIMER_POLL: usize = 3104;

/// Default client size in DIPs, and the smallest the window may get.
const DEFAULT_W: f32 = 1280.0;
const DEFAULT_H: f32 = 800.0;
const MIN_W: f32 = 940.0;
const MIN_H: f32 = 600.0;
pub const HEADER_H: f32 = 56.0;
pub const RAIL_W_FULL: f32 = 216.0;
pub const RAIL_W_COMPACT: f32 = 72.0;

const HERO_JPG: &[u8] = include_bytes!("../../assets/launcher/hero.jpg");

const NO_INSTALL: &str = "AmericasM isn't installed yet. Open Setup to install it.";

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Page {
    Home,
    Servers,
    Detail,
    Direct,
    Settings,
}

/// The page the launcher opens on: the server list, or Home until the setup checklist there has
/// been finished or dismissed.
fn start_page(onboarding_dismissed: bool) -> Page {
    if onboarding_dismissed {
        Page::Servers
    } else {
        Page::Home
    }
}

/// Category / mode filter chips on the Servers page.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ServerFilterKind {
    All,
    Roleplay,
    Freeroam,
    Drift,
    Favorites,
    Lan,
}

/// Server list filter pills.
pub const FILTERS: [(&str, ServerFilterKind); 6] = [
    ("All", ServerFilterKind::All),
    ("Roleplay", ServerFilterKind::Roleplay),
    ("Freeroam", ServerFilterKind::Freeroam),
    ("Drift", ServerFilterKind::Drift),
    ("Favorites", ServerFilterKind::Favorites),
    ("LAN", ServerFilterKind::Lan),
];

/// Active sort column on the Servers page.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum ServerSort {
    #[default]
    Players,
    Ping,
    Name,
}

pub const SORTS: [(&str, ServerSort); 3] = [
    ("Players", ServerSort::Players),
    ("Ping", ServerSort::Ping),
    ("Name", ServerSort::Name),
];

/// Owner-authored showcase metadata for one server, as the directory last reported it.
#[derive(Clone, Debug, Default)]
pub struct Showcase {
    pub icon_url: Option<String>,
    pub banner_url: Option<String>,
    pub description: Option<String>,
    pub website: Option<String>,
    pub discord: Option<String>,
}

/// Returns `true` when `entry` advertises both whitelist access and built-in F02 applications.
pub fn server_supports_in_launcher_apply(entry: &HubServerEntry) -> bool {
    let whitelisted = entry
        .tags
        .iter()
        .any(|t| t.eq_ignore_ascii_case("whitelisted") || t.eq_ignore_ascii_case("whitelist"));
    let apps = entry
        .tags
        .iter()
        .any(|t| t.eq_ignore_ascii_case("whitelist-apps") || t.eq_ignore_ascii_case("apply"));
    whitelisted && apps
}

/// Derives a server's public F02 whitelist HTTP base URL (`http://<host>:<udp_port + 2>`)
/// matching `americasm-server`'s default `AssetHttpServer` port offset.
pub fn whitelist_base_url_for_endpoint(endpoint: &str) -> Option<String> {
    let target = sanitize_direct_connect_addr(endpoint).ok()?;
    let http_port = target.port.saturating_add(2);
    if target.host.contains(':') {
        Some(format!("http://[{}]:{http_port}", target.host))
    } else {
        Some(format!("http://{}:{http_port}", target.host))
    }
}

fn fresh_whitelist_nonce() -> [u8; NONCE_BYTES] {
    let mut nonce = [0u8; NONCE_BYTES];
    if let Ok(id) = PlayerIdentity::generate() {
        nonce.copy_from_slice(&id.verifying_key_bytes()[..NONCE_BYTES]);
    } else {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        nonce.copy_from_slice(&nanos.to_le_bytes());
    }
    nonce
}

fn default_player_display_name() -> String {
    std::env::var("USERNAME")
        .ok()
        .map(|s| s.trim().chars().take(MAX_DISPLAY_NAME_LEN).collect::<String>())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Player".to_owned())
}

/// Per-field input state inside the Server Detail F02 Whitelist Application form.
pub enum WhitelistAnswer {
    Text(TextBox),
    Select(usize),
    Checkbox(bool),
}

/// Lifecycle phase of the F02 Whitelist Application card on the Server Detail page.
pub enum WhitelistPhase {
    Loading,
    Unavailable,
    Ready {
        form: Box<ApplicationFormSpec>,
        status: Option<Box<ApplicantStatusResponse>>,
        form_open: bool,
        submitting: bool,
        error: Option<String>,
    },
}

/// Where the server page's players and resources come from.
#[derive(Clone, Debug, PartialEq)]
pub enum ServerInfoState {
    /// Asking the masterlist.
    Loading,
    /// The masterlist answered.
    Ready(Box<ServerDetail>),
    /// The masterlist didn't answer.
    Failed,
    /// Not in the masterlist (LAN or a saved address), so nothing is shared.
    NotListed,
}

/// The server page's masterlist load, tagged with the server it belongs to.
#[derive(Clone, Debug)]
pub struct ServerInfoLoad {
    pub endpoint: String,
    pub state: ServerInfoState,
}

/// State for the Server Detail page's F02 Whitelist Apply / Status / Withdraw flow.
pub struct WhitelistPanel {
    pub endpoint: String,
    pub phase: WhitelistPhase,
    pub display_name: TextBox,
    pub answers: Vec<WhitelistAnswer>,
}

impl WhitelistPanel {
    pub fn loading(endpoint: &str) -> Self {
        Self {
            endpoint: endpoint.to_owned(),
            phase: WhitelistPhase::Loading,
            display_name: TextBox::new(&default_player_display_name()),
            answers: Vec::new(),
        }
    }

    pub fn sync_answers_to_form(&mut self, form: &ApplicationFormSpec) {
        if self.answers.len() == form.fields.len() {
            return;
        }
        self.answers = form
            .fields
            .iter()
            .map(|f| match f.field_type {
                FormFieldType::ShortText | FormFieldType::LongText => {
                    WhitelistAnswer::Text(TextBox::default())
                }
                FormFieldType::Select => WhitelistAnswer::Select(0),
                FormFieldType::Checkbox => WhitelistAnswer::Checkbox(false),
            })
            .collect();
    }

    #[cfg(test)]
    pub fn active_application(&self) -> Option<&BrowserApplicationRecord> {
        match &self.phase {
            WhitelistPhase::Ready {
                status: Some(st), ..
            } => st.active_application.as_ref(),
            _ => None,
        }
    }
}

type WhitelistLoadedPayload = (ApplicationFormSpec, Option<ApplicantStatusResponse>);

enum WhitelistEvent {
    Loaded {
        endpoint: String,
        result: Result<Box<WhitelistLoadedPayload>, String>,
    },
    Submitted {
        endpoint: String,
        result: Result<Box<BrowserApplicationRecord>, String>,
    },
    Withdrawn {
        endpoint: String,
        result: Result<Box<BrowserApplicationRecord>, String>,
    },
}

/// Live UI state for an explicit user-clicked `L4a` server asset pre-download.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum PrefetchUiState {
    #[default]
    Idle,
    Downloading {
        bytes_done: u64,
        bytes_total: u64,
        files_done: usize,
        files_total: usize,
    },
    Cached {
        files: usize,
        total_bytes: u64,
    },
    Failed(String),
}

impl PrefetchUiState {
    /// Percentage complete (`0..=100`) while downloading.
    pub fn percent(&self) -> u8 {
        match self {
            Self::Downloading {
                bytes_done,
                bytes_total,
                ..
            } if *bytes_total > 0 => {
                ((*bytes_done).saturating_mul(100) / *bytes_total).min(100) as u8
            }
            Self::Cached { .. } => 100,
            _ => 0,
        }
    }
}

enum PrefetchEvent {
    Progress {
        endpoint_key: String,
        progress: PrefetchProgress,
    },
    Finished {
        endpoint_key: String,
        result: Result<PrefetchReport, String>,
    },
}

pub enum Media {
    Loading,
    Ready(ImageId),
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToastKind {
    Info,
    Success,
    Error,
}

pub struct Toast {
    pub text: String,
    pub kind: ToastKind,
    pub born: Instant,
    pub ttl: Duration,
    pub closing: Option<Instant>,
}

struct Handoff {
    connect_target: Option<americasm_installer::ConnectTarget>,
    pending_recent: Option<americasm_installer::launch_watch::PendingRecentConnection>,
}

pub struct Hit {
    pub id: Id,
    pub r: R,
    pub cursor: Cursor,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Cursor {
    Hand,
    Text,
}

pub struct State {
    hwnd: HWND,
    gfx: Option<Gfx>,
    dpi: u32,
    pub size: (f32, f32),

    // Install and profile.
    target_dir: Option<PathBuf>,
    game_dir: Option<PathBuf>,
    known_servers_path: Option<PathBuf>,
    alerts_config_path: Option<PathBuf>,
    resource_cache_dir: Option<PathBuf>,
    pub local_resource_cache: LocalResourceCacheIndex,
    pub asset_manifests: HashMap<String, ServerAssetPreviewSource>,
    pub prefetch_specs: HashMap<String, (String, Vec<PrefetchAssetSpec>)>,
    pub prefetch_states: HashMap<String, PrefetchUiState>,
    prefetch_tx: Sender<PrefetchEvent>,
    prefetch_rx: Receiver<PrefetchEvent>,
    prefetch_cancel: Arc<AtomicBool>,
    cache_scan_tx: Sender<(u64, LocalResourceCacheIndex)>,
    cache_scan_rx: Receiver<(u64, LocalResourceCacheIndex)>,
    cache_scan_gen: u64,
    pub series_s: bool,
    /// The player follows the experimental update channel.
    pub experimental: bool,
    /// The player's answer to "send anonymous bug reports?" (Ask shows the popup).
    pub bug_consent: americasm_installer::bug_report::Consent,
    bug_rx: Option<Receiver<americasm_installer::bug_report::RunOutcome>>,
    pub onboarding_dismissed: bool,
    pub onboarding_active: bool,
    pub force_show_onboarding: bool,

    // Live data.
    pub entries: Vec<HubServerEntry>,
    pub showcase: HashMap<String, Showcase>,
    updates: Option<Receiver<Update>>,
    pub refreshing: bool,
    pub refreshed_once: bool,
    pub discovery_issue: Option<&'static str>,
    pub news: NewsFeed,
    news_rx: Option<Receiver<Result<NewsFeed, String>>>,
    pub news_tab: usize,
    pub preflight: PreflightReport,
    preflight_rx: Option<Receiver<PreflightReport>>,
    pub media: HashMap<String, Media>,
    media_tx: Sender<(String, Result<Vec<u8>, String>)>,
    media_rx: Receiver<(String, Result<Vec<u8>, String>)>,
    media_queue: VecDeque<String>,
    media_inflight: usize,
    media_cache: Option<PathBuf>,
    pub hero: Option<ImageId>,
    pub alert_tracker: AvailabilityAlertTracker,
    pub pending_alert_join: Option<PendingJoinConfirmation>,
    pub whitelist: Option<WhitelistPanel>,
    whitelist_tx: Sender<WhitelistEvent>,
    whitelist_rx: Receiver<WhitelistEvent>,
    /// Players, resources and peak for the open server page, from the masterlist.
    pub server_info: Option<ServerInfoLoad>,
    server_info_tx: Sender<(String, Option<ServerDetail>)>,
    server_info_rx: Receiver<(String, Option<ServerDetail>)>,
    /// The server page shows every resource instead of the first few rows.
    pub resources_expanded: bool,
    #[cfg(test)]
    pub whitelist_base_override: Option<String>,
    #[cfg(test)]
    pub prefetch_allow_loopback_test: bool,

    // Navigation and UI state.
    pub page: Page,
    pub page_t: f32,
    pub detail: Option<String>,
    pub filter: usize,
    /// The language pill picked (`LANGUAGE_FILTERS`).
    pub lang_filter: usize,
    /// The language name to show over the row's language chip under the mouse, drawn after
    /// the rows so no later row covers it.
    pub lang_tip: Option<(String, R)>,
    /// Where the rows' language chips were drawn last frame, and which one (if any) the
    /// mouse is over: moving onto or off one repaints, to show or hide its label.
    pub lang_chips: Vec<R>,
    pub over_lang_chip: Option<usize>,
    pub hide_empty: bool,
    pub hide_full: bool,
    pub sort: ServerSort,
    pub sort_asc: bool,
    pub search: TextBox,
    pub direct: TextBox,
    pub focus: Option<Id>,
    pub focus_visible: bool,
    pub caret_on: bool,
    pub hits: Vec<Hit>,
    pub hover: Option<Id>,
    pub pressed: Option<Id>,
    mouse: (f32, f32),
    tracking_mouse: bool,
    selecting: bool,
    pub scroll: HashMap<Page, (f32, f32)>,
    pub content_h: f32,
    pub view: R,
    pub clip: Option<R>,
    pub anim: Anim,
    last_frame: Option<Instant>,
    pub started: Instant,
    pub toasts: Vec<Toast>,
    launched: Option<Handoff>,
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

impl State {
    fn new(target_override: Option<PathBuf>) -> Self {
        let appdata_from_env = AppDataLayout::resolve();
        let target_dir = target_override
            .or_else(|| {
                appdata_from_env
                    .as_ref()
                    .and_then(|layout| read_appdata_launcher_config(layout).ok())
                    .and_then(|c| c.target_runtime_dir)
                    .filter(|d| d.is_dir())
            })
            .or_else(|| {
                default_saved_path_file()
                    .as_deref()
                    .and_then(load_saved_install_path)
            })
            .or_else(|| auto_detect_install_dirs().into_iter().next());
        let active_appdata = match target_dir.as_deref() {
            Some(d) => resolve_active_appdata_for_target(d, true),
            None if !is_portable_mode_enabled() => appdata_from_env.clone(),
            None => None,
        };
        let known_servers_path = if let Some(ref layout) = active_appdata {
            let p = layout.known_servers_path();
            guard_installer_mp_write_path(&p).ok().map(|()| p)
        } else {
            target_dir
                .as_deref()
                .and_then(|d| known_servers_path_for_target(d).ok())
        };
        let entries = known_servers_path
            .as_deref()
            .and_then(|p| load_hub_servers(p).ok())
            .unwrap_or_default();
        let alerts_config_path = known_servers_path
            .as_deref()
            .and_then(|p| p.parent().map(|dir| dir.join("availability_alerts.json")))
            .filter(|p| guard_installer_mp_write_path(p).is_ok())
            .or_else(|| {
                target_dir
                    .as_deref()
                    .and_then(|d| availability_alerts_path_for_target(d).ok())
            });
        let mut alert_tracker = alerts_config_path
            .as_deref()
            .and_then(|p| load_alert_config(p).ok())
            .map(AvailabilityAlertTracker::from_snapshot)
            .unwrap_or_default();
        alert_tracker.sync_favorites_from_hub_entries(&entries);
        let series_s = target_dir
            .as_deref()
            .map(|d| {
                resolve_effective_launch_settings_with(d, active_appdata.clone()).series_s_mode
            })
            .unwrap_or_else(|| {
                active_appdata
                    .as_ref()
                    .and_then(|layout| read_appdata_launcher_config(layout).ok())
                    .is_some_and(|c| c.series_s_mode)
            });
        let onboarding_dismissed = active_appdata
            .as_ref()
            .or(appdata_from_env.as_ref())
            .and_then(|layout| read_appdata_launcher_config(layout).ok())
            .is_some_and(|c| c.onboarding_dismissed);
        let direct_initial = entries
            .iter()
            .filter(|e| e.last_connected_unix != 0)
            .max_by_key(|e| e.last_connected_unix)
            .map(|e| e.endpoint.clone())
            .unwrap_or_default();
        let (media_tx, media_rx) = mpsc::channel();
        let (whitelist_tx, whitelist_rx) = mpsc::channel();
        let (server_info_tx, server_info_rx) = mpsc::channel();
        let (prefetch_tx, prefetch_rx) = mpsc::channel();
        let (cache_scan_tx, cache_scan_rx) = mpsc::channel();
        let resource_cache_dir =
            resolve_resource_cache_dir(target_dir.as_deref(), active_appdata.as_ref());
        // Avoid blocking startup/UI thread with synchronous 65k-entry `fs::read_dir` scans;
        // `WM_CREATE` (and folder switches / detail opens / prefetch completion) scan asynchronously.
        let local_resource_cache = LocalResourceCacheIndex::default();
        Self {
            hwnd: null_mut(),
            gfx: None,
            dpi: 96,
            size: (DEFAULT_W, DEFAULT_H),
            target_dir,
            game_dir: None,
            known_servers_path,
            alerts_config_path,
            resource_cache_dir,
            local_resource_cache,
            asset_manifests: HashMap::new(),
            prefetch_specs: HashMap::new(),
            prefetch_states: HashMap::new(),
            prefetch_tx,
            prefetch_rx,
            prefetch_cancel: Arc::new(AtomicBool::new(false)),
            cache_scan_tx,
            cache_scan_rx,
            cache_scan_gen: 0,
            series_s,
            experimental: read_update_channel() == UpdateChannel::Experimental,
            // Tests must not read this machine's answer: the one-time popup would cover the page.
            bug_consent: if cfg!(test) {
                americasm_installer::bug_report::Consent::No
            } else {
                AppDataLayout::resolve().map_or(
                    americasm_installer::bug_report::Consent::No,
                    |l| americasm_installer::bug_report::BugReportSettings::load(&l.app_dir).consent,
                )
            },
            bug_rx: None,
            onboarding_dismissed,
            onboarding_active: false,
            force_show_onboarding: false,
            entries,
            showcase: HashMap::new(),
            updates: None,
            refreshing: false,
            refreshed_once: false,
            discovery_issue: None,
            news: load_initial_news(default_news_cache_path().as_deref()),
            news_rx: None,
            news_tab: 0,
            preflight: PreflightReport::checking(),
            preflight_rx: None,
            media: HashMap::new(),
            media_tx,
            media_rx,
            media_queue: VecDeque::new(),
            media_inflight: 0,
            media_cache: default_media_cache_dir(),
            hero: None,
            alert_tracker,
            pending_alert_join: None,
            whitelist: None,
            whitelist_tx,
            whitelist_rx,
            server_info: None,
            server_info_tx,
            server_info_rx,
            resources_expanded: false,
            #[cfg(test)]
            whitelist_base_override: None,
            #[cfg(test)]
            prefetch_allow_loopback_test: false,
            page: start_page(onboarding_dismissed),
            page_t: 0.0,
            detail: None,
            filter: 0,
            lang_filter: 0,
            lang_tip: None,
            lang_chips: Vec::new(),
            over_lang_chip: None,
            hide_empty: false,
            hide_full: false,
            sort: ServerSort::Players,
            sort_asc: false,
            search: TextBox::default(),
            direct: TextBox::new(&direct_initial),
            focus: None,
            focus_visible: false,
            caret_on: true,
            hits: Vec::new(),
            hover: None,
            pressed: None,
            mouse: (-1.0, -1.0),
            tracking_mouse: false,
            selecting: false,
            scroll: HashMap::new(),
            content_h: 0.0,
            view: R::default(),
            clip: None,
            anim: Anim::default(),
            last_frame: None,
            started: Instant::now(),
            toasts: americasm_installer::update_health::update_check_path()
                .and_then(|p| americasm_installer::update_health::notice_at(&p, now_unix()))
                .map(|text| Toast {
                    text,
                    kind: ToastKind::Error,
                    born: Instant::now(),
                    ttl: Duration::from_secs(20),
                    closing: None,
                })
                .into_iter()
                .collect(),
            launched: None,
        }
    }

    pub fn installed(&self) -> bool {
        self.target_dir.is_some()
    }

    pub fn target_dir(&self) -> Option<&std::path::Path> {
        self.target_dir.as_deref()
    }

    pub fn game_dir(&self) -> Option<&std::path::Path> {
        self.game_dir.as_deref()
    }

    /// Completion state for the 3-step Home onboarding checklist:
    /// `(host_build_ready, game_files_ready, americasm_installed)`.
    pub fn onboarding_steps(&self) -> (bool, bool, bool) {
        let host_ready = self.target_dir.is_some()
            && (self.preflight.host_name.is_some()
                || self
                    .preflight
                    .checks
                    .iter()
                    .find(|c| c.kind == PreflightKind::HostRuntime)
                    .is_some_and(|c| c.tone == PreflightTone::Ready));
        let game_ready = self.game_dir.is_some();
        let installed = self.preflight.installed_version.is_some();
        (host_ready, game_ready, installed)
    }

    /// Whether the Home 3-step onboarding card is currently displayed.
    pub fn show_onboarding_card(&self) -> bool {
        if self.force_show_onboarding {
            return true;
        }
        if self.onboarding_dismissed {
            return false;
        }
        if self.onboarding_active {
            return true;
        }
        let (s1, s2, s3) = self.onboarding_steps();
        !self.preflight.is_checking && !(s1 && s2 && s3)
    }

    fn scale(&self) -> f32 {
        self.dpi as f32 / 96.0
    }

    pub fn invalidate(&self) {
        if !self.hwnd.is_null() {
            unsafe {
                InvalidateRect(self.hwnd, null(), 0);
            }
        }
    }

    // ---------------------------------------------------------------- data feeds

    fn start_background_work(&mut self) {
        let hwnd = self.hwnd as usize;
        if let Ok(rx) = start_news_refresh(default_news_cache_path(), move || unsafe {
            PostMessageW(hwnd as HWND, WM_APP_NEWS, 0, 0);
        }) {
            self.news_rx = Some(rx);
        }
        self.start_preflight();
        self.start_local_resource_cache_scan();
        self.refresh_servers();
        self.start_bug_reports();
    }

    /// Launcher app folder plus the log and crash-log files the game may have written.
    fn bug_report_paths(&self) -> Option<(PathBuf, Vec<PathBuf>, Vec<PathBuf>)> {
        let app_dir = AppDataLayout::resolve()?.app_dir;
        let mut layouts: Vec<AppDataLayout> = Vec::new();
        if let Some(l) = self
            .target_dir
            .as_deref()
            .and_then(|d| resolve_active_appdata_for_target(d, false))
        {
            layouts.push(l);
        }
        if let Some(l) = AppDataLayout::resolve() {
            layouts.push(l);
        }
        let mut logs: Vec<PathBuf> = Vec::new();
        let mut crashes: Vec<PathBuf> = Vec::new();
        for l in &layouts {
            logs.push(l.logs_dir.join("americasm.log"));
            logs.push(l.root.join("americasm.log"));
            crashes.push(l.data_mp_dir.join("asi-crash.log"));
        }
        if let Some(d) = &self.target_dir {
            logs.push(d.join("logs").join("americasm.log"));
            crashes.push(d.join("data-mp").join("asi-crash.log"));
        }
        logs.dedup();
        crashes.dedup();
        Some((app_dir, logs, crashes))
    }

    /// With reports on: looks for new problems and sends them on a worker thread.
    fn start_bug_reports(&mut self) {
        use americasm_installer::bug_report;
        if self.bug_consent != bug_report::Consent::Yes || self.bug_rx.is_some() {
            return;
        }
        let Some((app_dir, logs, crashes)) = self.bug_report_paths() else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        self.bug_rx = Some(rx);
        let hwnd = self.hwnd as usize;
        std::thread::spawn(move || {
            let out = bug_report::run_once(&app_dir, &logs, &crashes, &bug_report::send_report);
            let _ = tx.send(out);
            unsafe {
                PostMessageW(hwnd as HWND, WM_APP_BUG_REPORTS, 0, 0);
            }
        });
    }

    fn apply_bug_reports(&mut self) {
        let Some(rx) = &self.bug_rx else { return };
        let Ok(out) = rx.try_recv() else { return };
        self.bug_rx = None;
        if out.sent > 0 {
            self.toast(
                if out.sent == 1 {
                    "Sent an anonymous bug report to the developers. Thanks for helping!".to_owned()
                } else {
                    format!(
                        "Sent {} anonymous bug reports to the developers. Thanks for helping!",
                        out.sent
                    )
                },
                ToastKind::Success,
            );
        }
        self.invalidate();
    }

    /// Saves the player's answer (popup or Settings switch).
    fn set_bug_consent(&mut self, on: bool) {
        use americasm_installer::bug_report::{self, BugReportSettings};
        let Some((app_dir, _, crashes)) = self.bug_report_paths() else {
            self.toast("Couldn't save the bug report setting.", ToastKind::Error);
            return;
        };
        let mut s = BugReportSettings::load(&app_dir);
        s.set_consent(
            on,
            &bug_report::utc_ts(SystemTime::now()),
            bug_report::newest_mtime(&crashes),
        );
        if s.save(&app_dir).is_err() {
            self.toast("Couldn't save the bug report setting.", ToastKind::Error);
            return;
        }
        self.bug_consent = s.consent;
        if on {
            self.toast(
                "Anonymous bug reports are on. Thank you! Change it any time in Settings.",
                ToastKind::Success,
            );
        } else {
            bug_report::clear_queue(&app_dir);
            if self.page == Page::Settings {
                self.toast("Anonymous bug reports are off.", ToastKind::Info);
            }
        }
        self.invalidate();
    }

    fn start_preflight(&mut self) {
        let hwnd = self.hwnd as usize;
        self.preflight = PreflightReport::checking();
        if let Ok(rx) = start_preflight_check(self.target_dir.clone(), move || {
            if hwnd != 0 {
                unsafe {
                    PostMessageW(hwnd as HWND, WM_APP_PREFLIGHT, 0, 0);
                }
            }
        }) {
            self.preflight_rx = Some(rx);
        }
    }

    pub fn refresh_servers(&mut self) {
        if self.updates.is_some() || self.hwnd.is_null() {
            return;
        }
        let hwnd = self.hwnd as usize;
        match refresh::start(self.entries.clone(), move || unsafe {
            PostMessageW(hwnd as HWND, WM_APP_REFRESH, 0, 0);
        }) {
            Ok(rx) => {
                self.updates = Some(rx);
                self.refreshing = true;
                self.invalidate();
            }
            Err(_) => self.toast(
                "Couldn't look for servers. Direct Connect still works.",
                ToastKind::Error,
            ),
        }
    }

    fn apply_updates(&mut self) {
        let Some(rx) = &self.updates else { return };
        let now = now_unix();
        let pending: Vec<Update> = rx.try_iter().collect();
        let mut finished = false;
        let mut changed = false;
        let mut fired_any = false;
        for update in pending {
            match &update {
                Update::Discovered {
                    listings,
                    directory_failed,
                    lan_failed,
                    ..
                } => {
                    for l in listings {
                        let sc = Showcase {
                            icon_url: l.icon_url.clone(),
                            banner_url: l.banner_url.clone(),
                            description: l.description.clone(),
                            website: l.website.clone(),
                            discord: l.discord.clone(),
                        };
                        self.showcase
                            .insert(canonical_endpoint_key(&l.endpoint), sc);
                    }
                    self.discovery_issue = match (*directory_failed, *lan_failed) {
                        (true, true) => Some(
                            "The server list can't be reached right now. Saved servers and Direct Connect still work.",
                        ),
                        (true, false) => Some(
                            "The internet server list can't be reached right now. LAN and Direct Connect still work.",
                        ),
                        _ => None,
                    };
                }
                Update::Finished => finished = true,
                Update::Trust(_) | Update::Locales(_) | Update::Status(_) => {}
            }
            let fired = self.alert_tracker.ingest_refresh_update(&update, now);
            if !fired.is_empty() {
                fired_any = true;
                let notifier = WindowsDesktopNotifier;
                let _ = self
                    .alert_tracker
                    .dispatch_desktop_notifications(&fired, now, &notifier);
            }
            update.apply(&mut self.entries);
            changed = true;
        }
        if fired_any {
            self.persist_alerts();
        }
        if finished {
            self.updates = None;
            self.refreshing = false;
            self.refreshed_once = true;
        }
        if changed {
            self.invalidate();
        }
    }

    fn apply_news(&mut self) {
        if let Some(rx) = &self.news_rx
            && let Ok(res) = rx.try_recv()
        {
            if let Ok(feed) = res
                && !feed.items.is_empty()
            {
                self.news = feed;
                self.news_tab = self.news_tab.min(self.news.items.len().saturating_sub(1));
            }
            self.news_rx = None;
            self.invalidate();
        }
    }

    fn apply_preflight(&mut self) {
        if let Some(rx) = &self.preflight_rx
            && let Ok(report) = rx.try_recv()
        {
            self.game_dir = report.game_dir.clone();
            self.preflight = report;
            self.preflight_rx = None;
            let (s1, s2, s3) = self.onboarding_steps();
            if !(s1 && s2 && s3) && !self.onboarding_dismissed {
                self.onboarding_active = true;
            } else if s1
                && s2
                && s3
                && !self.onboarding_active
                && !self.force_show_onboarding
                && !self.onboarding_dismissed
            {
                let appdata = AppDataLayout::resolve();
                self.persist_onboarding_dismissed_with(appdata.as_ref());
            }
            self.invalidate();
        }
    }

    /// Returns the decoded image for a server media URL, fetching it in the background.
    pub fn media_image(&mut self, url: &str) -> Option<ImageId> {
        match self.media.get(url) {
            Some(Media::Ready(id)) => return Some(*id),
            Some(_) => return None,
            None => {}
        }
        if validate_media_url(url).is_none() || self.hwnd.is_null() {
            self.media.insert(url.to_owned(), Media::Failed);
            return None;
        }
        self.media.insert(url.to_owned(), Media::Loading);
        self.media_queue.push_back(url.to_owned());
        self.pump_media();
        None
    }

    fn pump_media(&mut self) {
        while self.media_inflight < 4
            && let Some(url) = self.media_queue.pop_front()
        {
            let tx = self.media_tx.clone();
            let cache = self.media_cache.clone();
            let hwnd = self.hwnd as usize;
            self.media_inflight += 1;
            let spawned = std::thread::Builder::new()
                .name("launcher-media".into())
                .spawn(move || {
                    let res = fetch_server_media_bytes(&url, cache.as_deref(), MEDIA_FETCH_TIMEOUT);
                    if tx.send((url, res)).is_ok() {
                        unsafe {
                            PostMessageW(hwnd as HWND, WM_APP_MEDIA, 0, 0);
                        }
                    }
                });
            if spawned.is_err() {
                self.media_inflight -= 1;
            }
        }
    }

    fn apply_media(&mut self) {
        let done: Vec<_> = self.media_rx.try_iter().collect();
        for (url, res) in done {
            self.media_inflight = self.media_inflight.saturating_sub(1);
            let state = match res {
                Ok(bytes) => self
                    .gfx
                    .as_mut()
                    .and_then(|g| g.load_image(&bytes, 1600))
                    .map_or(Media::Failed, Media::Ready),
                Err(_) => Media::Failed,
            };
            self.media.insert(url, state);
        }
        self.pump_media();
        self.invalidate();
    }

    // ---------------------------------------------------------------- derived data

    pub fn matches_filter_kind(e: &HubServerEntry, kind: ServerFilterKind) -> bool {
        let has_any = |needles: &[&str]| {
            let gm = e.gamemode.to_ascii_lowercase();
            needles.iter().any(|n| gm.contains(n))
                || e.tags.iter().any(|t| {
                    let tl = t.to_ascii_lowercase();
                    needles.iter().any(|n| tl.contains(n))
                })
                || e.name.to_ascii_lowercase().split(|c: char| !c.is_alphanumeric()).any(|w| {
                    needles.contains(&w)
                })
        };
        match kind {
            ServerFilterKind::All => true,
            ServerFilterKind::Roleplay => has_any(&["roleplay", "rp"]),
            ServerFilterKind::Freeroam => has_any(&["freeroam", "sandbox", "cruising", "stunts"]),
            ServerFilterKind::Drift => has_any(&["drift", "racing", "race"]),
            ServerFilterKind::Favorites => e.favorite,
            ServerFilterKind::Lan => e.lan,
        }
    }

    /// The language filter picked on the Servers page.
    pub fn language_filter(&self) -> LanguageFilter {
        LANGUAGE_FILTERS[self.lang_filter.min(LANGUAGE_FILTERS.len() - 1)].2
    }

    /// Servers in the picked category that the language pill `lang` keeps.
    pub fn language_count(&self, lang: LanguageFilter) -> usize {
        let kind = FILTERS[self.filter.min(FILTERS.len() - 1)].1;
        self.entries
            .iter()
            .filter(|e| Self::matches_filter_kind(e, kind) && lang.matches(e.locale.as_deref()))
            .count()
    }

    pub fn filter_count(&self, kind: ServerFilterKind) -> usize {
        self.entries
            .iter()
            .filter(|e| Self::matches_filter_kind(e, kind))
            .count()
    }

    pub fn filtered(&self) -> Vec<HubServerEntry> {
        let kind = FILTERS[self.filter.min(FILTERS.len() - 1)].1;
        let language = self.language_filter();
        let base_tab = match kind {
            ServerFilterKind::Favorites => HubTab::Favorites,
            ServerFilterKind::Lan => HubTab::Lan,
            _ => HubTab::All,
        };
        let mut out: Vec<HubServerEntry> =
            filter_hub_servers(&self.entries, &self.search.text, base_tab)
                .into_iter()
                .filter(|e| Self::matches_filter_kind(e, kind))
                .filter(|e| language.matches(e.locale.as_deref()))
                .filter(|e| {
                    if self.hide_empty {
                        let online_players = e.players.map_or(0, |p| p.0);
                        if online_players == 0 {
                            return false;
                        }
                    }
                    if self.hide_full
                        && let Some((p, m)) = e.players
                        && m > 0
                        && p >= m
                    {
                        return false;
                    }
                    true
                })
                .collect();
        let asc = self.sort_asc;
        match self.sort {
            ServerSort::Players => out.sort_by(|a, b| {
                let ap = a.players.map_or(0, |p| p.0);
                let bp = b.players.map_or(0, |p| p.0);
                let ord = if asc { ap.cmp(&bp) } else { bp.cmp(&ap) };
                ord.then_with(|| b.favorite.cmp(&a.favorite)).then_with(|| {
                    a.display_name()
                        .to_ascii_lowercase()
                        .cmp(&b.display_name().to_ascii_lowercase())
                })
            }),
            ServerSort::Ping => out.sort_by(|a, b| {
                let ap = a.ping_ms.unwrap_or(u32::MAX);
                let bp = b.ping_ms.unwrap_or(u32::MAX);
                let ord = if asc { ap.cmp(&bp) } else { bp.cmp(&ap) };
                ord.then_with(|| {
                    b.players
                        .map_or(0, |p| p.0)
                        .cmp(&a.players.map_or(0, |p| p.0))
                })
            }),
            ServerSort::Name => out.sort_by(|a, b| {
                let an = a.display_name().to_ascii_lowercase();
                let bn = b.display_name().to_ascii_lowercase();
                if asc { an.cmp(&bn) } else { bn.cmp(&an) }
            }),
        }
        out
    }

    pub fn popular_servers(&self, limit: usize) -> Vec<HubServerEntry> {
        let mut out: Vec<HubServerEntry> = self
            .entries
            .iter()
            .filter(|e| e.online != Some(false))
            .cloned()
            .collect();
        out.sort_by(|a, b| {
            let ap = a.players.map_or(0, |p| p.0);
            let bp = b.players.map_or(0, |p| p.0);
            bp.cmp(&ap)
                .then_with(|| b.favorite.cmp(&a.favorite))
                .then_with(|| a.ping_ms.unwrap_or(9999).cmp(&b.ping_ms.unwrap_or(9999)))
        });
        out.truncate(limit);
        out
    }

    pub fn showcase_for(&self, endpoint: &str) -> Showcase {
        self.showcase
            .get(&canonical_endpoint_key(endpoint))
            .cloned()
            .unwrap_or_default()
    }

    pub fn entry(&self, endpoint: &str) -> Option<&HubServerEntry> {
        self.entries
            .iter()
            .find(|e| e.endpoint.eq_ignore_ascii_case(endpoint))
    }

    /// Re-scans `<data-mp>\resource-cache` read-only synchronously (used in tests).
    #[cfg(test)]
    pub fn refresh_local_resource_cache(&mut self) {
        self.local_resource_cache = self
            .resource_cache_dir
            .as_deref()
            .map(LocalResourceCacheIndex::scan_read_only)
            .unwrap_or_default();
    }

    /// Scans `<data-mp>\resource-cache` read-only on a background thread so the Direct2D UI
    /// thread never stalls on large cache directories (`P2-3`).
    pub fn start_local_resource_cache_scan(&mut self) {
        self.cache_scan_gen = self.cache_scan_gen.wrapping_add(1).max(1);
        let scan_gen = self.cache_scan_gen;
        let Some(dir) = self.resource_cache_dir.clone() else {
            self.local_resource_cache = LocalResourceCacheIndex::default();
            return;
        };
        let tx = self.cache_scan_tx.clone();
        let w = self.hwnd as usize;
        let _ = std::thread::Builder::new()
            .name("launcher-cache-scan".to_owned())
            .spawn(move || {
                let idx = LocalResourceCacheIndex::scan_read_only(&dir);
                if tx.send((scan_gen, idx)).is_ok() && w != 0 {
                    // SAFETY: `tx.send` succeeded so `State` (and its live `HWND`) still owns `rx`.
                    unsafe { PostMessageW(w as HWND, WM_APP_CACHE_SCAN, 0, 0) };
                }
            });
    }

    /// Applies the newest completed background resource-cache scan result.
    pub fn apply_cache_scan(&mut self) {
        let mut latest = None;
        while let Ok((scan_gen, idx)) = self.cache_scan_rx.try_recv() {
            if scan_gen == self.cache_scan_gen {
                latest = Some(idx);
            }
        }
        if let Some(idx) = latest {
            self.local_resource_cache = idx;
            self.invalidate();
        }
    }

    /// Signals all in-flight background prefetch threads to stop cleanly before launch/destroy.
    fn cancel_prefetch_workers(&mut self) {
        self.prefetch_cancel.store(true, Ordering::Release);
        self.prefetch_cancel = Arc::new(AtomicBool::new(false));
    }

    /// Computes the local unforgeable Delta-MB download preview for `entry` against the
    /// read-only `<data-mp>\resource-cache` index (zero disk I/O during frame paint).
    pub fn delta_preview_for(&self, entry: &HubServerEntry) -> Option<DeltaDownloadPreview> {
        let key = canonical_endpoint_key(&entry.endpoint);
        if let Some(source) = self.asset_manifests.get(&key) {
            return DeltaDownloadPreview::compute(source, &self.local_resource_cache);
        }
        let advertised = entry
            .delta_manifest_bytes
            .or_else(|| parse_advertised_size_from_tags(&entry.tags))?;
        DeltaDownloadPreview::compute(
            &ServerAssetPreviewSource::AdvertisedTotalBytes(advertised),
            &self.local_resource_cache,
        )
    }

    /// Returns `true` when `endpoint` has published `L4a` pre-download specs so Server Detail
    /// only renders the `Pre-download` button for servers that actually publish manifests (`R2-P1-3`).
    pub fn has_prefetch_specs(&self, endpoint: &str) -> bool {
        let key = canonical_endpoint_key(endpoint);
        self.prefetch_specs.contains_key(&key)
    }

    /// Returns the active `L4a` pre-download UI state for `endpoint`.
    pub fn prefetch_state_for(&self, endpoint: &str) -> PrefetchUiState {
        let key = canonical_endpoint_key(endpoint);
        self.prefetch_states
            .get(&key)
            .cloned()
            .unwrap_or(PrefetchUiState::Idle)
    }

    /// Starts an explicit user-clicked `L4a` parallel asset pre-download for `endpoint`.
    ///
    /// Strictly invoked from `Id::PreDownload` click handling (NEVER on hover or page open),
    /// always passing [`PrefetchConfig::explicit_user_click`] (`PrefetchTrigger::UserClicked`).
    pub fn start_explicit_prefetch(&mut self, endpoint: &str) {
        let key = canonical_endpoint_key(endpoint);
        if matches!(
            self.prefetch_states.get(&key),
            Some(PrefetchUiState::Downloading { .. })
        ) {
            return;
        }
        if let Some(entry) = self.entry(endpoint).cloned()
            && let Some(preview) = self.delta_preview_for(&entry)
            && preview.is_instant()
        {
            self.prefetch_states.insert(
                key,
                PrefetchUiState::Cached {
                    files: preview.total_assets,
                    total_bytes: preview.total_bytes,
                },
            );
            self.toast("All server assets are already cached.", ToastKind::Success);
            self.invalidate();
            return;
        }
        let Some((host_port, specs)) = self.prefetch_specs.get(&key).cloned() else {
            self.toast(
                "This server doesn't offer pre-download yet. Its files download when you join.",
                ToastKind::Info,
            );
            self.invalidate();
            return;
        };
        let Some(cache_dir) = self.resource_cache_dir.clone() else {
            self.toast(
                "Install AmericasM first so cached server assets have a destination folder.",
                ToastKind::Error,
            );
            self.invalidate();
            return;
        };
        let total_bytes: u64 = specs.iter().map(|s| s.expected_size).sum();
        let files_total = specs.len();
        self.prefetch_states.insert(
            key.clone(),
            PrefetchUiState::Downloading {
                bytes_done: 0,
                bytes_total: total_bytes,
                files_done: 0,
                files_total,
            },
        );
        self.invalidate();

        let tx = self.prefetch_tx.clone();
        let w = self.hwnd as usize;
        let mut cfg = PrefetchConfig::explicit_user_click(host_port, cache_dir);
        cfg.cancel = Some(Arc::clone(&self.prefetch_cancel));
        #[cfg(test)]
        if self.prefetch_allow_loopback_test {
            cfg = cfg.with_loopback_test_opt_in();
        }
        let _ = std::thread::Builder::new()
            .name("launcher-prefetch".to_owned())
            .spawn(move || {
                let tx_prog = tx.clone();
                let key_prog = key.clone();
                let res = prefetch_assets_parallel(&cfg, &specs, move |progress| {
                    if tx_prog
                        .send(PrefetchEvent::Progress {
                            endpoint_key: key_prog.clone(),
                            progress,
                        })
                        .is_ok()
                        && w != 0
                    {
                        // SAFETY: `tx_prog.send` succeeded so `State` (and its live `HWND`) still owns `rx`.
                        unsafe { PostMessageW(w as HWND, WM_APP_PREFETCH, 0, 0) };
                    }
                })
                .map_err(|e| e.to_string());
                if tx
                    .send(PrefetchEvent::Finished {
                        endpoint_key: key,
                        result: res,
                    })
                    .is_ok()
                    && w != 0
                {
                    // SAFETY: `tx.send` succeeded so `State` (and its live `HWND`) still owns `rx`.
                    unsafe { PostMessageW(w as HWND, WM_APP_PREFETCH, 0, 0) };
                }
            });
    }

    /// Applies queued progress and completion events from the background `L4a` prefetcher.
    pub fn apply_prefetch(&mut self) {
        let mut events = Vec::new();
        while let Ok(ev) = self.prefetch_rx.try_recv() {
            events.push(ev);
        }
        if events.is_empty() {
            return;
        }
        for ev in events {
            match ev {
                PrefetchEvent::Progress {
                    endpoint_key,
                    progress,
                } => {
                    let (prev_bytes, prev_files) = match self.prefetch_states.get(&endpoint_key) {
                        Some(PrefetchUiState::Downloading {
                            bytes_done,
                            files_done,
                            ..
                        }) => (*bytes_done, *files_done),
                        _ => (0, 0),
                    };
                    self.prefetch_states.insert(
                        endpoint_key,
                        PrefetchUiState::Downloading {
                            bytes_done: prev_bytes
                                .max(progress.total_bytes_done)
                                .min(progress.total_bytes),
                            bytes_total: progress.total_bytes,
                            files_done: prev_files
                                .max(progress.files_completed)
                                .min(progress.files_total),
                            files_total: progress.files_total,
                        },
                    );
                }
                PrefetchEvent::Finished {
                    endpoint_key,
                    result,
                } => match result {
                    Ok(report) => {
                        self.start_local_resource_cache_scan();
                        self.prefetch_states.insert(
                            endpoint_key,
                            PrefetchUiState::Cached {
                                files: report.total_files,
                                total_bytes: report.total_bytes,
                            },
                        );
                        let msg = if report.bytes_downloaded == 0 {
                            "This server's files are already downloaded. You can join right away."
                                .to_owned()
                        } else {
                            let mb = (report.bytes_downloaded as f64 / (1024.0 * 1024.0)).max(0.1);
                            format!("Downloaded {mb:.1} MB. You can join right away.")
                        };
                        self.toast(msg, ToastKind::Success);
                    }
                    Err(err) => {
                        self.prefetch_states
                            .insert(endpoint_key, PrefetchUiState::Failed(err.clone()));
                        self.toast(format!("Pre-download failed: {err}"), ToastKind::Error);
                    }
                },
            }
        }
        self.invalidate();
    }

    pub fn last_played(&self) -> Option<&HubServerEntry> {
        self.entries
            .iter()
            .filter(|e| e.last_connected_unix != 0)
            .max_by_key(|e| e.last_connected_unix)
    }

    pub fn online_counts(&self) -> (usize, u32) {
        let mut servers = 0;
        let mut players = 0u32;
        for e in &self.entries {
            if e.online == Some(true) || (e.online.is_none() && e.listed) {
                servers += 1;
                players += e.players.map_or(0, |p| u32::from(p.0));
            }
        }
        (servers, players)
    }

    pub fn recents(&self) -> Vec<HubServerEntry> {
        let mut r: Vec<_> = self
            .entries
            .iter()
            .filter(|e| e.last_connected_unix != 0)
            .cloned()
            .collect();
        r.sort_by_key(|e| std::cmp::Reverse(e.last_connected_unix));
        r.truncate(6);
        r
    }

    // ---------------------------------------------------------------- feedback

    pub fn toast(&mut self, text: impl Into<String>, kind: ToastKind) {
        let text = text.into();
        self.toasts.retain(|t| t.text != text);
        let ttl = Duration::from_millis(if kind == ToastKind::Error { 7000 } else { 4200 });
        self.toasts.push(Toast {
            text,
            kind,
            born: Instant::now(),
            ttl,
            closing: None,
        });
        if self.toasts.len() > 3 {
            self.toasts.remove(0);
        }
        if !self.hwnd.is_null() {
            unsafe {
                SetTimer(self.hwnd, TIMER_TOAST, 250, None);
            }
        }
        self.invalidate();
    }

    fn tick_toasts(&mut self) {
        let now = Instant::now();
        self.toasts.retain(|t| {
            t.closing
                .is_none_or(|c| now.duration_since(c) < Duration::from_millis(400))
        });
        for t in &mut self.toasts {
            if t.closing.is_none() && now.duration_since(t.born) >= t.ttl {
                t.closing = Some(now);
            }
        }
        if self.toasts.is_empty() && !self.hwnd.is_null() {
            unsafe {
                KillTimer(self.hwnd, TIMER_TOAST);
            }
        }
        self.invalidate();
    }

    // ---------------------------------------------------------------- actions

    pub fn go(&mut self, page: Page) {
        if page == self.page {
            if let Some(s) = self.scroll.get_mut(&page) {
                s.1 = 0.0;
            }
            self.invalidate();
            return;
        }
        self.page = page;
        self.page_t = 0.0;
        self.anim.forget_rows();
        if self.focus.as_ref().is_some_and(Id::is_input) {
            self.focus = None;
        }
        if page == Page::Direct {
            self.focus = Some(Id::DirectInput);
            self.direct.select_all();
            self.start_caret();
        }
        if page == Page::Servers && !self.refreshing && self.refreshed_once {
            self.refresh_servers();
        }
        self.invalidate();
    }

    pub fn open_detail(&mut self, endpoint: &str) {
        self.detail = Some(endpoint.to_owned());
        self.scroll.insert(Page::Detail, (0.0, 0.0));
        self.resources_expanded = false;
        self.start_local_resource_cache_scan();
        self.start_server_info_load(endpoint);
        self.go(Page::Detail);
        if self
            .entry(endpoint)
            .is_some_and(server_supports_in_launcher_apply)
        {
            self.start_whitelist_load(endpoint);
        } else {
            self.whitelist = None;
        }
    }

    /// Loads players, resources and peak for the server page from the masterlist, like the
    /// website. Servers the masterlist doesn't list (LAN, saved addresses) have nothing to load.
    pub fn start_server_info_load(&mut self, endpoint: &str) {
        let server_id = self
            .entry(endpoint)
            .filter(|e| e.listed && !e.lan)
            .map(|e| e.server_id.trim().to_owned())
            .filter(|id| !id.is_empty());
        let Some(server_id) = server_id else {
            self.server_info = Some(ServerInfoLoad {
                endpoint: endpoint.to_owned(),
                state: ServerInfoState::NotListed,
            });
            return;
        };
        self.server_info = Some(ServerInfoLoad {
            endpoint: endpoint.to_owned(),
            state: ServerInfoState::Loading,
        });
        if self.hwnd.is_null() {
            return;
        }
        let tx = self.server_info_tx.clone();
        let w = self.hwnd as usize;
        let ep = endpoint.to_owned();
        let base = refresh::masterlist_url();
        let _ = std::thread::Builder::new()
            .name("launcher-server-info".to_owned())
            .spawn(move || {
                let detail = fetch_server_detail(&base, &server_id, Duration::from_secs(4));
                if tx.send((ep, detail)).is_ok() && w != 0 {
                    unsafe {
                        PostMessageW(w as HWND, WM_APP_SERVER_INFO, 0, 0);
                    }
                }
            });
    }

    /// Takes finished server-page loads; answers for a page that was left are dropped.
    pub fn apply_server_info(&mut self) {
        while let Ok((ep, detail)) = self.server_info_rx.try_recv() {
            if let Some(load) = self.server_info.as_mut()
                && load.endpoint.eq_ignore_ascii_case(&ep)
            {
                load.state = match detail {
                    Some(d) => ServerInfoState::Ready(Box::new(d)),
                    None => ServerInfoState::Failed,
                };
                self.invalidate();
            }
        }
    }

    /// The server-page data for `endpoint`, if that page's load is the current one.
    pub fn server_info_for(&self, endpoint: &str) -> Option<&ServerInfoState> {
        self.server_info
            .as_ref()
            .filter(|l| l.endpoint.eq_ignore_ascii_case(endpoint))
            .map(|l| &l.state)
    }

    /// Esc: leave a text box, else leave the server page, else clear the search.
    pub fn on_escape(&mut self) {
        if self.focus.as_ref().is_some_and(Id::is_input) {
            self.focus = None;
        } else if self.page == Page::Detail {
            self.go(Page::Servers);
        } else if self.page == Page::Servers && !self.search.text.is_empty() {
            self.search.set("");
        }
        self.invalidate();
    }

    fn whitelist_base_url(&self, endpoint: &str) -> Option<String> {
        #[cfg(test)]
        if let Some(ref base) = self.whitelist_base_override {
            return Some(base.clone());
        }
        whitelist_base_url_for_endpoint(endpoint)
    }

    fn load_player_identity(&self, create_if_missing: bool) -> Result<PlayerIdentity, String> {
        let key_path = player_id_key_path(self.target_dir.as_deref())
            .ok_or_else(|| "Couldn't locate your player identity key path.".to_owned())?;
        if create_if_missing {
            PlayerIdentity::load_or_generate(&key_path)
                .map_err(|e| format!("Couldn't prepare your player ID: {e}"))
        } else {
            PlayerIdentity::load(&key_path)
                .map_err(|e| format!("Player ID not created yet: {e}"))
        }
    }

    pub fn start_whitelist_load(&mut self, endpoint: &str) {
        let ep = endpoint.to_owned();
        let Some(base_url) = self.whitelist_base_url(&ep) else {
            self.whitelist = Some(WhitelistPanel {
                endpoint: ep,
                phase: WhitelistPhase::Unavailable,
                display_name: TextBox::new(&default_player_display_name()),
                answers: Vec::new(),
            });
            return;
        };
        let keep_name = self
            .whitelist
            .as_ref()
            .filter(|w| w.endpoint.eq_ignore_ascii_case(&ep))
            .map(|w| w.display_name.text.clone());
        let mut panel = WhitelistPanel::loading(&ep);
        if let Some(name) = keep_name {
            panel.display_name = TextBox::new(&name);
        }
        self.whitelist = Some(panel);
        if self.hwnd.is_null() {
            return;
        }
        let identity = self.load_player_identity(false).ok();
        let tx = self.whitelist_tx.clone();
        let w = self.hwnd as usize;
        let _ = std::thread::Builder::new()
            .name("launcher-whitelist".to_owned())
            .spawn(move || {
                let res = (|| -> Result<(ApplicationFormSpec, Option<ApplicantStatusResponse>), String> {
                    let client = WhitelistBrowserClient::new(&base_url, Duration::from_secs(4))
                        .map_err(|e| format!("{e}"))?;
                    let form = client.fetch_form().map_err(|e| format!("{e}"))?;
                    if !form.enabled {
                        return Err("This server isn't taking in-launcher applications right now.".to_owned());
                    }
                    let status = if let Some(ref id) = identity {
                        let q = SignedApplicationStatusQuery::sign(
                            id,
                            &form.server_id,
                            now_unix(),
                            fresh_whitelist_nonce(),
                        );
                        match client.fetch_status(&q) {
                            Ok(st) => {
                                if !st.unread_notifications.is_empty() {
                                    let ids: Vec<String> = st
                                        .unread_notifications
                                        .iter()
                                        .map(|n| n.notification_id.clone())
                                        .collect();
                                    let ack = SignedNotificationAck::sign(
                                        id,
                                        &form.server_id,
                                        ids,
                                        now_unix(),
                                        fresh_whitelist_nonce(),
                                    );
                                    let _ = client.ack_notifications(&ack);
                                }
                                Some(st)
                            }
                            Err(_) => None,
                        }
                    } else {
                        None
                    };
                    Ok((form, status))
                })();
                if tx
                    .send(WhitelistEvent::Loaded {
                        endpoint: ep,
                        result: res.map(Box::new),
                    })
                    .is_ok()
                    && w != 0
                {
                    unsafe {
                        PostMessageW(w as HWND, WM_APP_WHITELIST, 0, 0);
                    }
                }
            });
    }

    pub fn validate_whitelist_form(&self) -> Result<(String, String, Vec<ApplicationAnswer>), String> {
        let panel = self
            .whitelist
            .as_ref()
            .ok_or_else(|| "Whitelist form is not loaded.".to_owned())?;
        let WhitelistPhase::Ready { form, .. } = &panel.phase else {
            return Err("Whitelist form is still loading.".to_owned());
        };
        let display_name = panel.display_name.text.trim().to_owned();
        if display_name.is_empty() {
            return Err("Enter your display name before submitting.".to_owned());
        }
        let mut answers = Vec::with_capacity(form.fields.len());
        for (i, field) in form.fields.iter().enumerate() {
            let value = match panel.answers.get(i) {
                Some(WhitelistAnswer::Text(tb)) => tb.text.trim().to_owned(),
                Some(WhitelistAnswer::Select(idx)) => field
                    .options
                    .get(*idx)
                    .cloned()
                    .unwrap_or_default(),
                Some(WhitelistAnswer::Checkbox(on)) => {
                    if *on {
                        "true".to_owned()
                    } else {
                        "false".to_owned()
                    }
                }
                None => String::new(),
            };
            if field.required {
                let missing = match field.field_type {
                    FormFieldType::Checkbox => value != "true",
                    _ => value.is_empty(),
                };
                if missing {
                    return Err(format!("Please fill in \"{}\".", field.label));
                }
            }
            if value.chars().count() > field.max_len {
                return Err(format!(
                    "\"{}\" must be at most {} characters.",
                    field.label, field.max_len
                ));
            }
            answers.push(ApplicationAnswer {
                field_id: field.id.clone(),
                value,
            });
        }
        Ok((form.server_id.clone(), display_name, answers))
    }

    fn submit_whitelist(&mut self) {
        let Some(ep) = self.whitelist.as_ref().map(|w| w.endpoint.clone()) else {
            return;
        };
        let (server_id, display_name, answers) = match self.validate_whitelist_form() {
            Ok(v) => v,
            Err(msg) => {
                if let Some(panel) = self.whitelist.as_mut()
                    && let WhitelistPhase::Ready { error, .. } = &mut panel.phase
                {
                    *error = Some(msg);
                }
                return;
            }
        };
        let identity = match self.load_player_identity(true) {
            Ok(id) => id,
            Err(msg) => {
                self.toast(msg, ToastKind::Error);
                return;
            }
        };
        let Some(base_url) = self.whitelist_base_url(&ep) else {
            self.toast("Invalid server address.", ToastKind::Error);
            return;
        };
        if let Some(panel) = self.whitelist.as_mut()
            && let WhitelistPhase::Ready {
                submitting, error, ..
            } = &mut panel.phase
        {
            if *submitting {
                return;
            }
            *submitting = true;
            *error = None;
        }
        let signed = SignedApplicationSubmit::sign(
            &identity,
            &server_id,
            display_name,
            answers,
            now_unix(),
            fresh_whitelist_nonce(),
        );
        if self.hwnd.is_null() {
            return;
        }
        let tx = self.whitelist_tx.clone();
        let w = self.hwnd as usize;
        let _ = std::thread::Builder::new()
            .name("launcher-wl-submit".to_owned())
            .spawn(move || {
                let res = WhitelistBrowserClient::new(&base_url, Duration::from_secs(5))
                    .and_then(|c| c.submit_application(&signed))
                    .map_err(|e| format!("{e}"));
                if tx
                    .send(WhitelistEvent::Submitted {
                        endpoint: ep,
                        result: res.map(Box::new),
                    })
                    .is_ok()
                    && w != 0
                {
                    unsafe {
                        PostMessageW(w as HWND, WM_APP_WHITELIST, 0, 0);
                    }
                }
            });
    }

    fn withdraw_whitelist(&mut self) {
        let Some((ep, server_id, app_id)) = self.whitelist.as_ref().and_then(|w| {
            let WhitelistPhase::Ready {
                form,
                status: Some(st),
                submitting,
                ..
            } = &w.phase
            else {
                return None;
            };
            if *submitting {
                return None;
            }
            let app = st.active_application.as_ref()?;
            if app.status != ApplicationStatus::Pending {
                return None;
            }
            Some((
                w.endpoint.clone(),
                form.server_id.clone(),
                app.application_id.clone(),
            ))
        }) else {
            return;
        };
        let identity = match self.load_player_identity(false) {
            Ok(id) => id,
            Err(msg) => {
                self.toast(msg, ToastKind::Error);
                return;
            }
        };
        let Some(base_url) = self.whitelist_base_url(&ep) else {
            return;
        };
        if let Some(panel) = self.whitelist.as_mut()
            && let WhitelistPhase::Ready {
                submitting, error, ..
            } = &mut panel.phase
        {
            *submitting = true;
            *error = None;
        }
        let signed = SignedApplicationWithdraw::sign(
            &identity,
            &server_id,
            &app_id,
            now_unix(),
            fresh_whitelist_nonce(),
        );
        if self.hwnd.is_null() {
            return;
        }
        let tx = self.whitelist_tx.clone();
        let w = self.hwnd as usize;
        let _ = std::thread::Builder::new()
            .name("launcher-wl-withdraw".to_owned())
            .spawn(move || {
                let res = WhitelistBrowserClient::new(&base_url, Duration::from_secs(5))
                    .and_then(|c| c.withdraw_application(&signed))
                    .map_err(|e| format!("{e}"));
                if tx
                    .send(WhitelistEvent::Withdrawn {
                        endpoint: ep,
                        result: res.map(Box::new),
                    })
                    .is_ok()
                    && w != 0
                {
                    unsafe {
                        PostMessageW(w as HWND, WM_APP_WHITELIST, 0, 0);
                    }
                }
            });
    }

    pub fn apply_whitelist(&mut self) {
        let mut events = Vec::new();
        while let Ok(ev) = self.whitelist_rx.try_recv() {
            events.push(ev);
        }
        if events.is_empty() {
            return;
        }
        for ev in events {
            match ev {
                WhitelistEvent::Loaded { endpoint, result } => {
                    if !self
                        .detail
                        .as_deref()
                        .is_some_and(|d| d.eq_ignore_ascii_case(&endpoint))
                    {
                        continue;
                    }
                    let notif = result
                        .as_ref()
                        .ok()
                        .and_then(|pair| pair.1.as_ref())
                        .and_then(|st| st.unread_notifications.first())
                        .map(|n| (n.status, n.decision_note.clone()));
                    let Some(panel) = self.whitelist.as_mut() else {
                        continue;
                    };
                    match result {
                        Ok(boxed) => {
                            let (form, status) = *boxed;
                            panel.sync_answers_to_form(&form);
                            panel.phase = WhitelistPhase::Ready {
                                form: Box::new(form),
                                status: status.map(Box::new),
                                form_open: false,
                                submitting: false,
                                error: None,
                            };
                        }
                        Err(_) => {
                            panel.phase = WhitelistPhase::Unavailable;
                        }
                    }
                    if let Some((st, note)) = notif {
                        let (msg, kind) = match st {
                            ApplicationStatus::Accepted => (
                                "Your whitelist application was approved. You can join now."
                                    .to_owned(),
                                ToastKind::Success,
                            ),
                            ApplicationStatus::Rejected => (
                                if note.trim().is_empty() {
                                    "Your whitelist application was declined.".to_owned()
                                } else {
                                    format!("Application declined: {}", note.trim())
                                },
                                ToastKind::Info,
                            ),
                            _ => ("Whitelist application status updated.".to_owned(), ToastKind::Info),
                        };
                        self.toast(msg, kind);
                    }
                }
                WhitelistEvent::Submitted { endpoint, result } => {
                    let Some(panel) = self
                        .whitelist
                        .as_mut()
                        .filter(|w| w.endpoint.eq_ignore_ascii_case(&endpoint))
                    else {
                        continue;
                    };
                    match result {
                        Ok(record) => {
                            let record = *record;
                            if let WhitelistPhase::Ready {
                                form,
                                status,
                                form_open,
                                submitting,
                                error,
                            } = &mut panel.phase
                            {
                                *submitting = false;
                                *form_open = false;
                                *error = None;
                                *status = Some(Box::new(ApplicantStatusResponse {
                                    server_id: form.server_id.clone(),
                                    identity_id: record.identity_id.clone(),
                                    whitelisted: record.status == ApplicationStatus::Accepted,
                                    applications_enabled: true,
                                    can_submit: false,
                                    cooldown_remaining_secs: 0,
                                    active_application: Some(record),
                                    history: Vec::new(),
                                    unread_notifications: Vec::new(),
                                }));
                            }
                            self.toast(
                                "Whitelist application submitted. Check back here for approval.",
                                ToastKind::Success,
                            );
                        }
                        Err(msg) => {
                            if let WhitelistPhase::Ready {
                                submitting, error, ..
                            } = &mut panel.phase
                            {
                                *submitting = false;
                                *error = Some(format!("Couldn't submit application: {msg}"));
                            }
                        }
                    }
                }
                WhitelistEvent::Withdrawn { endpoint, result } => {
                    let Some(panel) = self
                        .whitelist
                        .as_mut()
                        .filter(|w| w.endpoint.eq_ignore_ascii_case(&endpoint))
                    else {
                        continue;
                    };
                    match result {
                        Ok(record) => {
                            let record = *record;
                            if let WhitelistPhase::Ready {
                                form,
                                status,
                                submitting,
                                error,
                                ..
                            } = &mut panel.phase
                            {
                                *submitting = false;
                                *error = None;
                                *status = Some(Box::new(ApplicantStatusResponse {
                                    server_id: form.server_id.clone(),
                                    identity_id: record.identity_id.clone(),
                                    whitelisted: false,
                                    applications_enabled: true,
                                    can_submit: true,
                                    cooldown_remaining_secs: 0,
                                    active_application: Some(record),
                                    history: Vec::new(),
                                    unread_notifications: Vec::new(),
                                }));
                            }
                            self.toast("Whitelist application withdrawn.", ToastKind::Info);
                        }
                        Err(msg) => {
                            if let WhitelistPhase::Ready {
                                submitting, error, ..
                            } = &mut panel.phase
                            {
                                *submitting = false;
                                *error = Some(format!("Couldn't withdraw application: {msg}"));
                            }
                        }
                    }
                }
            }
        }
        self.invalidate();
    }

    fn start_caret(&mut self) {
        self.caret_on = true;
        if !self.hwnd.is_null() {
            unsafe {
                SetTimer(self.hwnd, TIMER_CARET, 530, None);
            }
        }
    }

    fn focused_box(&mut self) -> Option<&mut TextBox> {
        match self.focus {
            Some(Id::Search) => Some(&mut self.search),
            Some(Id::DirectInput) => Some(&mut self.direct),
            Some(Id::WhitelistDisplayName) => {
                self.whitelist.as_mut().map(|w| &mut w.display_name)
            }
            Some(Id::WhitelistTextField(idx)) => self.whitelist.as_mut().and_then(|w| {
                match w.answers.get_mut(idx) {
                    Some(WhitelistAnswer::Text(tb)) => Some(tb),
                    _ => None,
                }
            }),
            _ => None,
        }
    }

    fn focused_box_max_len(&self) -> usize {
        match self.focus {
            Some(Id::WhitelistDisplayName) => MAX_DISPLAY_NAME_LEN,
            Some(Id::WhitelistTextField(idx)) => self
                .whitelist
                .as_ref()
                .and_then(|w| match &w.phase {
                    WhitelistPhase::Ready { form, .. } => form.fields.get(idx).map(|f| f.max_len),
                    _ => None,
                })
                .unwrap_or(MAX_ANSWER_LEN),
            _ => 300,
        }
    }

    pub fn connect(&mut self, raw: &str) {
        let Some(target_dir) = self.target_dir.clone() else {
            self.toast(NO_INSTALL, ToastKind::Error);
            return;
        };
        let raw = raw.trim().to_owned();
        if americasm_installer::hub::catalog::is_directory_join_link(&raw) {
            if !self.shell_open("open", &raw) {
                self.toast("Couldn't open the server join page.", ToastKind::Error);
            }
            return;
        }
        if raw.is_empty() {
            self.toast(
                "Enter a server address first, or pick a server.",
                ToastKind::Error,
            );
            return;
        }
        let Ok(target) = sanitize_direct_connect_addr(&raw) else {
            self.toast(
                "That address doesn't look right. Use host:port, for example play.example.com:30120.",
                ToastKind::Error,
            );
            return;
        };
        let addr = target.to_server_addr();
        let pending_recent = self.known_servers_path.as_ref().map(|ks| {
            let existing_name = self.entry(&addr).map(|e| e.name.clone());
            americasm_installer::launch_watch::PendingRecentConnection::new(
                ks.clone(),
                addr.clone(),
                existing_name,
            )
        });
        if self.game_already_running(&target_dir, Some(&target)) {
            return;
        }
        self.cancel_prefetch_workers();
        self.launched = Some(Handoff {
            connect_target: Some(target),
            pending_recent,
        });
        unsafe {
            DestroyWindow(self.hwnd);
        }
    }

    pub fn play(&mut self) {
        let Some(target_dir) = self.target_dir.clone() else {
            if super::open_setup_window(None) {
                unsafe {
                    DestroyWindow(self.hwnd);
                }
            } else {
                self.toast("Couldn't open AmericasM Setup.", ToastKind::Error);
            }
            return;
        };
        if self.game_already_running(&target_dir, None) {
            return;
        }
        self.cancel_prefetch_workers();
        self.launched = Some(Handoff {
            connect_target: None,
            pending_recent: None,
        });
        unsafe {
            DestroyWindow(self.hwnd);
        }
    }

    fn game_already_running(
        &mut self,
        target_dir: &std::path::Path,
        target: Option<&americasm_installer::ConnectTarget>,
    ) -> bool {
        let eff = resolve_effective_launch_settings(target_dir, true);
        if let Ok(spec) = build_game_launch_spec_with_appdata(
            target_dir,
            target,
            eff.series_s_mode,
            eff.appdata_layout.as_ref(),
        ) && let Some(window) = super::running_program_window(&spec.larp_exe)
        {
            super::bring_to_front(window);
            self.toast(
                "AmericasM is already running, so it was brought to the front. Close it first to join another server.",
                ToastKind::Error,
            );
            return true;
        }
        false
    }

    pub fn toggle_favorite(&mut self, endpoint: &str) {
        let Some(entry) = self.entry(endpoint).cloned() else {
            return;
        };
        let new_fav = !entry.favorite;
        let Some(ks) = self.known_servers_path.clone() else {
            self.toast(
                "Favorites need an installed AmericasM profile.",
                ToastKind::Error,
            );
            return;
        };
        if let Err(err) = set_hub_server_favorite(&ks, &entry.endpoint, new_fav, Some(&entry.name))
        {
            self.toast(
                format!("Couldn't save the favorite: {err}"),
                ToastKind::Error,
            );
            return;
        }
        for e in &mut self.entries {
            if e.endpoint.eq_ignore_ascii_case(&entry.endpoint) {
                e.favorite = new_fav;
                e.saved = true;
            }
        }
        if self
            .alert_tracker
            .on_favorite_toggled(&entry.endpoint, entry.display_name(), new_fav)
            .is_ok()
        {
            self.persist_alerts();
        }
        self.toast(
            if new_fav {
                format!(
                    "{} added to favorites. You'll get a notice when it comes online or has room.",
                    entry.display_name()
                )
            } else {
                format!("{} removed from favorites.", entry.display_name())
            },
            ToastKind::Success,
        );
    }

    fn persist_alerts(&self) {
        let path = self.alerts_config_path.clone().or_else(|| {
            self.target_dir
                .as_deref()
                .and_then(|d| availability_alerts_path_for_target(d).ok())
        });
        if let Some(path) = path {
            let _ = save_alert_config(&path, &self.alert_tracker.to_snapshot());
        }
    }

    fn set_series_s(&mut self, on: bool) {
        self.series_s = on;
        if let Some(target_dir) = self.target_dir.clone() {
            let saved = if let Some(layout) = resolve_active_appdata_for_target(&target_dir, true) {
                let mut cfg = read_appdata_launcher_config(&layout).unwrap_or_default();
                cfg.series_s_mode = on;
                if cfg.target_runtime_dir.is_none() {
                    cfg.target_runtime_dir = Some(target_dir.clone());
                }
                write_appdata_launcher_config(&layout, &cfg).is_ok()
            } else {
                let mut cfg = read_launcher_config(&target_dir).unwrap_or_default();
                cfg.series_s_mode = on;
                write_launcher_config(&target_dir, &cfg).is_ok()
            };
            if !saved {
                self.toast("Couldn't save the performance setting.", ToastKind::Error);
            }
        }
        self.invalidate();
    }

    fn set_experimental(&mut self, on: bool) {
        let channel = if on {
            UpdateChannel::Experimental
        } else {
            UpdateChannel::Stable
        };
        match save_update_channel(channel) {
            Ok(_) => {
                self.experimental = on;
                self.toast(
                    if on {
                        "Experimental builds on. The next Play downloads the newest test build."
                    } else {
                        "Experimental builds off. The next Play goes back to the stable release."
                    },
                    ToastKind::Success,
                );
            }
            Err(_) => self.toast("Couldn't save the update setting.", ToastKind::Error),
        }
        self.invalidate();
    }

    fn copy(&mut self, text: &str, what: &str) {
        if super::copy_text_to_clipboard(self.hwnd, text) {
            self.toast(format!("{what} copied."), ToastKind::Success);
        } else {
            self.toast("Couldn't copy to the clipboard.", ToastKind::Error);
        }
    }

    fn shell_open(&mut self, verb: &str, target: &str) -> bool {
        let wide = to_wide(target);
        let verb = to_wide(verb);
        let r = unsafe {
            windows_sys::Win32::UI::Shell::ShellExecuteW(
                self.hwnd,
                verb.as_ptr(),
                wide.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            )
        };
        (r as isize) > 32
    }

    fn open_logs(&mut self) {
        let dir = self
            .target_dir
            .as_deref()
            .and_then(|d| resolve_active_appdata_for_target(d, false))
            .map(|l| l.logs_dir)
            .filter(|d| d.is_dir())
            .or_else(|| {
                self.target_dir
                    .as_ref()
                    .map(|d| d.join("logs"))
                    .filter(|d| d.is_dir())
            });
        match dir {
            Some(d) => {
                if !self.shell_open("explore", &d.to_string_lossy()) {
                    self.toast("Couldn't open the logs folder.", ToastKind::Error);
                }
            }
            None => self.toast(
                "There are no logs yet. They appear after the first game start.",
                ToastKind::Info,
            ),
        }
    }

    fn export_crash(&mut self) {
        let Some(target_dir) = self.target_dir.clone() else {
            self.toast(NO_INSTALL, ToastKind::Error);
            return;
        };
        let out = super::known_desktop_dir().unwrap_or_else(|| target_dir.join("logs"));
        match export_redacted_crash_bundle(&target_dir, &out) {
            Ok(report) => self.toast(
                format!(
                    "Report saved to {} with personal details removed.",
                    report.bundle_path.display()
                ),
                ToastKind::Success,
            ),
            Err(err) => self.toast(format!("Couldn't save the report: {err}"), ToastKind::Error),
        }
    }

    fn backup_id(&mut self) {
        let Some(key) = player_id_key_path(self.target_dir.as_deref()) else {
            self.toast("Couldn't find this PC's player ID.", ToastKind::Error);
            return;
        };
        let Some(out) = super::known_desktop_dir() else {
            self.toast("Couldn't find your Desktop folder.", ToastKind::Error);
            return;
        };
        match backup_player_id(&key, &out) {
            Ok(file) => self.toast(
                format!(
                    "Player ID saved to {}. Keep it private: whoever has it plays as you.",
                    file.display()
                ),
                ToastKind::Success,
            ),
            Err(err) => self.toast(
                format!("Couldn't back up the player ID: {err}"),
                ToastKind::Error,
            ),
        }
    }

    fn restore_id(&mut self) {
        let Some(key) = player_id_key_path(self.target_dir.as_deref()) else {
            self.toast("Couldn't find this PC's player ID.", ToastKind::Error);
            return;
        };
        let Some(src) =
            super::pick_file_modern(self.hwnd, "Choose your AmericasM player ID backup")
        else {
            return;
        };
        let Some(id) = read_player_id(&src) else {
            self.toast(
                "That file is not an AmericasM player ID backup.",
                ToastKind::Error,
            );
            return;
        };
        if read_player_id(&key).as_deref() == Some(id.as_str()) {
            self.toast(
                "This PC already plays with that player ID.",
                ToastKind::Info,
            );
            return;
        }
        let ask = format!(
            "Play as the player in this backup?\n\n{}\n\nYour characters on each server follow this ID. The player ID this PC has now is kept next to it, not deleted.",
            src.display()
        );
        if !super::ask_yes_no(self.hwnd, "Restore player ID", &ask) {
            return;
        }
        match restore_player_id(&key, &src) {
            Ok(_) => self.toast(
                "Player ID restored. Join a server to get your characters back.",
                ToastKind::Success,
            ),
            Err(err) => self.toast(
                format!("Couldn't restore the player ID: {err}"),
                ToastKind::Error,
            ),
        }
    }

    fn detect_display_game_dir(install_dir: &Path) -> Option<PathBuf> {
        // Strictly O(1) metadata/text check on the UI thread (never runs `detect_host` binary
        // scans here); `start_preflight()` resolves VODKA/env game-dir paths off-thread and
        // populates `self.game_dir` in `apply_preflight()`.
        match inspect_game_dir_file(install_dir) {
            GameDirFile::Valid(p) => Some(p),
            GameDirFile::Missing if install_dir.is_absolute() && is_game_dir(install_dir) => {
                Some(install_dir.to_path_buf())
            }
            GameDirFile::Missing | GameDirFile::Invalid => None,
        }
    }

    fn apply_selected_folder_with(
        &mut self,
        picked: PathBuf,
        saved_path_file: Option<&Path>,
        appdata: Option<&AppDataLayout>,
    ) {
        self.cancel_prefetch_workers();
        self.prefetch_states.clear();
        self.target_dir = Some(picked.clone());
        self.game_dir = Self::detect_display_game_dir(&picked);
        let active_appdata =
            resolve_active_appdata_for_target(&picked, true).or_else(|| appdata.cloned());
        self.known_servers_path = if let Some(ref layout) = active_appdata {
            let p = layout.known_servers_path();
            guard_installer_mp_write_path(&p).ok().map(|()| p)
        } else {
            known_servers_path_for_target(&picked).ok()
        };
        self.alerts_config_path = self
            .known_servers_path
            .as_deref()
            .and_then(|p| p.parent().map(|dir| dir.join("availability_alerts.json")))
            .filter(|p| guard_installer_mp_write_path(p).is_ok())
            .or_else(|| availability_alerts_path_for_target(&picked).ok());
        self.resource_cache_dir =
            resolve_resource_cache_dir(Some(&picked), active_appdata.as_ref());
        self.local_resource_cache = LocalResourceCacheIndex::default();
        self.start_local_resource_cache_scan();
        if let Some(sf) = saved_path_file {
            let _ = save_install_path(sf, &picked);
        }
        if let Some(layout) = appdata {
            let mut cfg = read_appdata_launcher_config(layout).unwrap_or_default();
            cfg.target_runtime_dir = Some(picked.clone());
            let _ = write_appdata_launcher_config(layout, &cfg);
        }
        self.start_preflight();
        if inspect_install(&picked, None).is_ok_and(|st| st.installed) {
            self.toast(
                "Switched launcher folder. Checking your build...",
                ToastKind::Success,
            );
        } else {
            self.toast(
                "Selected folder. Click Verify & repair to install AmericasM there.",
                ToastKind::Info,
            );
        }
        self.invalidate();
    }

    fn change_folder(&mut self) {
        let Some(picked) = super::pick_folder_titled(
            self.hwnd,
            self.target_dir.as_deref(),
            "Select your launcher folder (e.g. larp, VODKA)",
        ) else {
            return;
        };
        let saved = default_saved_path_file();
        let appdata = AppDataLayout::resolve();
        self.apply_selected_folder_with(picked, saved.as_deref(), appdata.as_ref());
    }

    fn apply_selected_game_dir(&mut self, chosen: PathBuf) -> bool {
        let Some(target_dir) = self.target_dir.clone() else {
            self.toast("Choose your launcher folder first.", ToastKind::Error);
            self.invalidate();
            return false;
        };
        if !is_game_dir(&chosen) {
            self.toast(
                "That folder doesn't contain game_scarlett_master.exe.",
                ToastKind::Error,
            );
            self.invalidate();
            return false;
        }
        match set_game_dir_file(&target_dir, &chosen) {
            Ok(_) => {
                self.game_dir = Some(chosen);
                self.start_preflight();
                self.toast("Game files folder saved.", ToastKind::Success);
                self.invalidate();
                true
            }
            Err(err) => {
                self.toast(
                    format!("Couldn't save the game files folder: {err}"),
                    ToastKind::Error,
                );
                self.invalidate();
                false
            }
        }
    }

    fn change_game_files(&mut self) {
        if self.target_dir.is_none() {
            self.toast("Choose your launcher folder first.", ToastKind::Error);
            self.invalidate();
            return;
        }
        let Some(chosen) = super::pick_folder_titled(
            self.hwnd,
            self.game_dir.as_deref(),
            "Select your game files folder (holds game_scarlett_master.exe)",
        ) else {
            return;
        };
        self.apply_selected_game_dir(chosen);
    }

    fn persist_onboarding_dismissed_with(&mut self, appdata: Option<&AppDataLayout>) {
        self.onboarding_dismissed = true;
        if let Some(layout) = appdata {
            let mut cfg = read_appdata_launcher_config(layout).unwrap_or_default();
            if !cfg.onboarding_dismissed {
                cfg.onboarding_dismissed = true;
                if cfg.target_runtime_dir.is_none() {
                    cfg.target_runtime_dir = self.target_dir.clone();
                }
                let _ = write_appdata_launcher_config(layout, &cfg);
            }
        }
    }

    fn dismiss_onboarding(&mut self) {
        self.onboarding_active = false;
        self.force_show_onboarding = false;
        let appdata = AppDataLayout::resolve();
        self.persist_onboarding_dismissed_with(appdata.as_ref());
        self.invalidate();
    }

    fn show_setup_guide(&mut self) {
        self.force_show_onboarding = true;
        self.go(Page::Home);
        self.scroll.insert(Page::Home, (0.0, 0.0));
        self.invalidate();
    }

    fn open_setup(&mut self) {
        if super::open_setup_window(self.target_dir.as_deref()) {
            self.toast("AmericasM Setup opened in a new window.", ToastKind::Info);
        } else {
            self.toast("Couldn't open AmericasM Setup.", ToastKind::Error);
        }
    }

    pub fn click(&mut self, id: Id) {
        match id {
            Id::Nav(p) => self.go(p),
            Id::StatusPill => self.go(Page::Settings),
            Id::Play => self.play(),
            Id::Resume => {
                if let Some(e) = self.last_played().map(|e| e.endpoint.clone()) {
                    self.connect(&e);
                }
            }
            Id::HomeServer(i) => {
                if let Some(e) = self.popular_servers(3).get(i).map(|e| e.endpoint.clone()) {
                    self.open_detail(&e);
                }
            }
            Id::NewsTab(i) => self.news_tab = i,
            Id::Filter(i) => {
                self.filter = usize::from(i).min(FILTERS.len() - 1);
                self.scroll.insert(Page::Servers, (0.0, 0.0));
                self.anim.forget_rows();
            }
            Id::LangFilter(i) => {
                self.lang_filter = usize::from(i).min(LANGUAGE_FILTERS.len() - 1);
                self.scroll.insert(Page::Servers, (0.0, 0.0));
                self.anim.forget_rows();
            }
            Id::ToggleHideEmpty => {
                self.hide_empty = !self.hide_empty;
                self.scroll.insert(Page::Servers, (0.0, 0.0));
                self.anim.forget_rows();
            }
            Id::ToggleHideFull => {
                self.hide_full = !self.hide_full;
                self.scroll.insert(Page::Servers, (0.0, 0.0));
                self.anim.forget_rows();
            }
            Id::Sort(i) => {
                let picked = SORTS[usize::from(i).min(SORTS.len() - 1)].1;
                if self.sort == picked {
                    self.sort_asc = !self.sort_asc;
                } else {
                    self.sort = picked;
                    self.sort_asc = matches!(picked, ServerSort::Ping | ServerSort::Name);
                }
                self.anim.forget_rows();
            }
            Id::Search => {
                self.focus = Some(Id::Search);
                self.start_caret();
            }
            Id::Refresh => self.refresh_servers(),
            Id::Row(i) => {
                if let Some(e) = self.filtered().get(i).map(|e| e.endpoint.clone()) {
                    self.open_detail(&e);
                }
            }
            Id::RowStar(i) => {
                if let Some(e) = self.filtered().get(i).map(|e| e.endpoint.clone()) {
                    self.toggle_favorite(&e);
                }
            }
            Id::RowJoin(i) => {
                if let Some(e) = self.filtered().get(i).map(|e| e.endpoint.clone()) {
                    self.connect(&e);
                }
            }
            Id::ResourcesToggle => self.resources_expanded = !self.resources_expanded,
            Id::Back => self.go(Page::Servers),
            Id::CopyAddr => {
                if let Some(d) = self.detail.clone() {
                    self.copy(&d, "Server address");
                }
            }
            Id::CopyJoinLink => {
                if let Some(d) = self.detail.clone() {
                    self.copy(&americasm_installer::deeplink::build_join_link(&d), "Join link");
                }
            }
            Id::Join => {
                if let Some(d) = self.detail.clone() {
                    self.connect(&d);
                }
            }
            Id::PreDownload => {
                if let Some(d) = self.detail.clone() {
                    self.start_explicit_prefetch(&d);
                }
            }
            Id::Favorite => {
                if let Some(d) = self.detail.clone() {
                    self.toggle_favorite(&d);
                }
            }
            Id::Website | Id::Discord => {
                if let Some(d) = self.detail.clone() {
                    let sc = self.showcase_for(&d);
                    let url = if id == Id::Website {
                        sc.website.as_deref().and_then(validate_website_url)
                    } else {
                        sc.discord.as_deref().and_then(validate_discord_invite_url)
                    };
                    match url {
                        Some(u) => {
                            if !self.shell_open("open", &u) {
                                self.toast("Couldn't open your web browser.", ToastKind::Error);
                            }
                        }
                        None => self.toast("That link isn't safe to open.", ToastKind::Error),
                    }
                }
            }
            Id::WhitelistToggleForm => {
                if let Some(panel) = self.whitelist.as_mut()
                    && let WhitelistPhase::Ready {
                        form_open, error, ..
                    } = &mut panel.phase
                {
                    *form_open = !*form_open;
                    *error = None;
                    if *form_open {
                        self.focus = Some(Id::WhitelistDisplayName);
                        self.start_caret();
                        // Scroll smoothly so the newly opened inline form glides into view.
                        let s = self.scroll.entry(Page::Detail).or_insert((0.0, 0.0));
                        s.1 = s.1.max(360.0);
                    }
                }
            }
            Id::WhitelistRefresh => {
                if let Some(ep) = self.detail.clone() {
                    self.start_whitelist_load(&ep);
                }
            }
            Id::WhitelistDisplayName => {
                self.focus = Some(Id::WhitelistDisplayName);
                self.start_caret();
            }
            Id::WhitelistTextField(idx) => {
                self.focus = Some(Id::WhitelistTextField(idx));
                self.start_caret();
            }
            Id::WhitelistOptionField(idx) => {
                if let Some(panel) = self.whitelist.as_mut()
                    && let WhitelistPhase::Ready { form, error, .. } = &mut panel.phase
                {
                    *error = None;
                    if let Some(field) = form.fields.get(idx) {
                        match panel.answers.get_mut(idx) {
                            Some(WhitelistAnswer::Select(sel)) if !field.options.is_empty() => {
                                *sel = (*sel + 1) % field.options.len();
                            }
                            Some(WhitelistAnswer::Checkbox(on)) => {
                                *on = !*on;
                            }
                            _ => {}
                        }
                    }
                }
            }
            Id::WhitelistSubmit => self.submit_whitelist(),
            Id::WhitelistWithdraw => self.withdraw_whitelist(),
            Id::DirectInput => {
                self.focus = Some(Id::DirectInput);
                self.start_caret();
            }
            Id::Connect => {
                let t = self.direct.text.clone();
                self.connect(&t);
            }
            Id::SeriesToggle => self.set_series_s(!self.series_s),
            Id::ExperimentalToggle => self.set_experimental(!self.experimental),
            Id::BugReportsToggle => self.set_bug_consent(
                self.bug_consent != americasm_installer::bug_report::Consent::Yes,
            ),
            Id::BugConsentYes => self.set_bug_consent(true),
            Id::BugConsentNo => self.set_bug_consent(false),
            Id::Recent(i) => {
                if let Some(e) = self.recents().get(i).map(|e| e.endpoint.clone()) {
                    self.connect(&e);
                }
            }
            Id::ChangeFolder => self.change_folder(),
            Id::ChangeGameFiles => self.change_game_files(),
            Id::DismissOnboarding => self.dismiss_onboarding(),
            Id::ShowSetupGuide => self.show_setup_guide(),
            Id::Repair => self.open_setup(),
            Id::Recheck => {
                self.start_preflight();
                self.toast("Checking your install again.", ToastKind::Info);
            }
            Id::BackupIdentity => self.backup_id(),
            Id::RestoreIdentity => self.restore_id(),
            Id::OpenLogs => self.open_logs(),
            Id::ExportCrash => self.export_crash(),
            Id::AlertJoin(aid) => {
                match self.alert_tracker.request_join_from_alert(aid, now_unix()) {
                    Ok(p) => self.pending_alert_join = Some(p),
                    Err(err) => self.toast(
                        format!("Couldn't prepare the join: {err}"),
                        ToastKind::Error,
                    ),
                }
            }
            Id::AlertDismiss(aid) => {
                if self.alert_tracker.dismiss_alert(aid).is_ok() {
                    if self
                        .pending_alert_join
                        .as_ref()
                        .is_some_and(|p| p.alert_id == aid)
                    {
                        self.pending_alert_join = None;
                    }
                    self.persist_alerts();
                }
            }
            Id::AlertConfirm(aid) => {
                if let Some(p) = self.pending_alert_join.take() {
                    match self.alert_tracker.confirm_join_from_alert(
                        aid,
                        &p.confirmation_token,
                        now_unix(),
                    ) {
                        Ok(confirmed) => {
                            self.persist_alerts();
                            let addr = confirmed.connect_target.to_server_addr();
                            self.connect(&addr);
                        }
                        Err(err) => self.toast(format!("Couldn't join: {err}"), ToastKind::Error),
                    }
                }
            }
            Id::AlertCancel(aid) => {
                self.alert_tracker.cancel_join_confirmation(aid);
                self.pending_alert_join = None;
            }
            Id::ToastClose => {
                let now = Instant::now();
                for t in &mut self.toasts {
                    t.closing.get_or_insert(now);
                }
            }
        }
        self.invalidate();
    }

    // ---------------------------------------------------------------- input

    fn hit_at(&self, x: f32, y: f32) -> Option<&Hit> {
        self.hits.iter().rev().find(|h| h.r.contains(x, y))
    }

    fn mouse_pos(&self, lparam: LPARAM) -> (f32, f32) {
        let x = f32::from((lparam & 0xFFFF) as u16 as i16);
        let y = f32::from(((lparam >> 16) & 0xFFFF) as u16 as i16);
        (x / self.scale(), y / self.scale())
    }

    fn place_caret_from_mouse(&mut self, extend: bool) {
        let Some(field) = self
            .focus
            .clone()
            .and_then(|f| self.hits.iter().find(|h| h.id == f).map(|h| h.r))
        else {
            return;
        };
        let mono = self.focus == Some(Id::DirectInput);
        let t = pages::input_style(mono);
        let lead = pages::input_text_left(mono);
        let mx = self.mouse.0;
        let Some(mut g) = self.gfx.take() else { return };
        if let Some(tb) = self.focused_box() {
            let local = mx - field.x - lead + tb.scroll;
            let text = tb.text.clone();
            let u = g.hit_index(&text, t, local);
            let ci = tb.char_at_utf16(u);
            tb.caret = ci;
            if !extend {
                tb.anchor = ci;
            }
        }
        self.gfx = Some(g);
        self.caret_on = true;
    }

    fn on_text_key(&mut self, vk: u16) -> bool {
        let ctrl = unsafe { GetKeyState(i32::from(VK_CONTROL)) } < 0;
        let shift = unsafe { GetKeyState(i32::from(VK_SHIFT)) } < 0;
        let is_search = self.focus == Some(Id::Search);
        let max_len = self.focused_box_max_len();
        let hwnd = self.hwnd;
        let mut copy_text = None;
        let mut changed = false;
        let Some(tb) = self.focused_box() else {
            return false;
        };
        match vk {
            VK_LEFT => tb.move_caret(-1, ctrl, shift),
            VK_RIGHT => tb.move_caret(1, ctrl, shift),
            VK_HOME => tb.move_caret(-2, false, shift),
            VK_END => tb.move_caret(2, false, shift),
            VK_BACK => changed = tb.backspace(ctrl),
            VK_DELETE => changed = tb.delete(ctrl),
            _ if ctrl && vk == u16::from(b'A') => tb.select_all(),
            _ if ctrl && (vk == u16::from(b'C') || vk == u16::from(b'X')) => {
                if tb.has_selection() {
                    copy_text = Some(tb.selected_text());
                    if vk == u16::from(b'X') {
                        changed = tb.backspace(false);
                    }
                }
            }
            _ if ctrl && vk == u16::from(b'V') => {
                if let Some(clip) = read_clipboard(hwnd) {
                    changed = tb.insert(&clip, max_len);
                }
            }
            _ => return false,
        }
        if let Some(t) = copy_text {
            super::copy_text_to_clipboard(hwnd, &t);
        }
        self.caret_on = true;
        if changed && is_search {
            self.scroll.insert(Page::Servers, (0.0, 0.0));
            self.anim.forget_rows();
        }
        self.invalidate();
        true
    }

    fn on_char(&mut self, ch: u32) {
        let Some(c) = char::from_u32(ch) else { return };
        if c.is_control() {
            return;
        }
        let is_search = self.focus == Some(Id::Search);
        let max_len = self.focused_box_max_len();
        if let Some(tb) = self.focused_box() {
            tb.insert(&c.to_string(), max_len);
            self.caret_on = true;
            if is_search {
                self.scroll.insert(Page::Servers, (0.0, 0.0));
                self.anim.forget_rows();
            }
            self.invalidate();
        }
    }

    fn move_focus(&mut self, backwards: bool) {
        let mut order: Vec<Id> = Vec::new();
        for h in &self.hits {
            if h.id != Id::ToastClose && !order.contains(&h.id) {
                order.push(h.id.clone());
            }
        }
        if order.is_empty() {
            return;
        }
        let n = order.len();
        let next = match self
            .focus
            .as_ref()
            .and_then(|f| order.iter().position(|x| x == f))
        {
            Some(i) if backwards => (i + n - 1) % n,
            Some(i) => (i + 1) % n,
            None if backwards => n - 1,
            None => 0,
        };
        let id = order[next].clone();
        self.focus_visible = true;
        self.focus = Some(id.clone());
        if id.is_input() {
            if let Some(tb) = self.focused_box() {
                tb.select_all();
            }
            self.start_caret();
        }
        if let Some(h) = self.hits.iter().find(|h| h.id == id).map(|h| h.r) {
            let view = self.view;
            if h.y < view.y {
                self.scroll_by(-(view.y - h.y) - 16.0);
            } else if h.bottom() > view.bottom() {
                self.scroll_by(h.bottom() - view.bottom() + 16.0);
            }
        }
        self.invalidate();
    }

    pub fn scroll_by(&mut self, dy: f32) {
        let max = (self.content_h - self.view.h).max(0.0);
        let s = self.scroll.entry(self.page).or_insert((0.0, 0.0));
        s.1 = (s.1 + dy).clamp(0.0, max);
        self.invalidate();
    }

    // ---------------------------------------------------------------- painting

    fn render(&mut self) {
        let Some(mut g) = self.gfx.take() else { return };
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        unsafe {
            GetClientRect(self.hwnd, &raw mut rc);
        }
        let pw = (rc.right - rc.left).max(1) as u32;
        let ph = (rc.bottom - rc.top).max(1) as u32;
        if g.ensure_hwnd_target(
            windows::Win32::Foundation::HWND(self.hwnd.cast()),
            pw,
            ph,
            self.dpi as f32,
        )
        .is_err()
        {
            self.gfx = Some(g);
            return;
        }
        if self.hero.is_none() {
            self.hero = g.load_image(HERO_JPG, 0);
        }
        self.size = (pw as f32 / self.scale(), ph as f32 / self.scale());
        self.paint_frame(&mut g);
        if g.end().is_err() {
            g.discard_target();
            self.invalidate();
        }
        self.gfx = Some(g);
        self.schedule_frames();
    }

    /// Paints one full frame into `g` (the window and offscreen captures share this).
    pub fn paint_frame(&mut self, g: &mut Gfx) {
        let now = Instant::now();
        let dt = self
            .last_frame
            .map_or(1.0 / 60.0, |t| now.duration_since(t).as_secs_f32())
            .clamp(0.0, 1.0 / 24.0);
        self.last_frame = Some(now);
        self.anim.dt = dt;
        self.anim.busy = false;
        self.hits.clear();
        g.begin(ui::BG_CANVAS);
        pages::paint(self, g);
        let (mx, my) = self.mouse;
        let hover = self.hit_at(mx, my).map(|h| h.id.clone());
        if hover != self.hover {
            self.hover = hover;
            self.anim.busy = true;
        }
    }

    /// While anything animates, ask for the next frame right away. WM_PAINT
    /// has the lowest message priority, so input is never starved, and the
    /// render target's EndDraw waits for vsync, so frames are paced by the
    /// monitor (60/144/240 Hz) instead of the 15.6 ms Windows timer tick.
    fn schedule_frames(&mut self) {
        if self.hwnd.is_null() {
            return;
        }
        if self.anim.busy {
            self.invalidate();
        } else {
            self.last_frame = None;
        }
    }
}

fn read_clipboard(hwnd: HWND) -> Option<String> {
    const CF_UNICODETEXT: u32 = 13;
    unsafe {
        if OpenClipboard(hwnd) == 0 {
            return None;
        }
        let h = GetClipboardData(CF_UNICODETEXT);
        let mut out = None;
        if !h.is_null() {
            let p = GlobalLock(h).cast::<u16>();
            if !p.is_null() {
                let mut len = 0usize;
                while len < 4096 && *p.add(len) != 0 {
                    len += 1;
                }
                out = Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, len)));
                GlobalUnlock(h);
            }
        }
        CloseClipboard();
        out
    }
}

/// Opens the launcher. Returns when the window closes; a chosen launch continues in the
/// launch splash.
pub fn run(target_override: Option<PathBuf>) -> Result<()> {
    let _com = super::ComGuard::init();
    let mut state = Box::new(State::new(target_override));
    state.gfx = Some(Gfx::new().map_err(|e| anyhow::anyhow!("graphics init failed: {e}"))?);

    unsafe {
        let hinstance = GetModuleHandleW(null());
        let class_name = to_wide("AmericasMLauncher2Wnd");
        let icon_big = super::load_app_icon(hinstance, 32);
        let icon_small = super::load_app_icon(hinstance, 16);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: icon_big,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: icon_small,
        };
        RegisterClassExW(&raw const wc);

        let dpi = GetDpiForSystem().max(96);
        let (w, h) = initial_window_size(dpi);
        let ptr = Box::into_raw(state);
        let title = to_wide("AmericasM");
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            w,
            h,
            null_mut(),
            null_mut(),
            hinstance,
            ptr.cast(),
        );
        if hwnd.is_null() {
            drop(Box::from_raw(ptr));
            anyhow::bail!("failed to create the AmericasM launcher window");
        }
        super::apply_dark_titlebar(hwnd);
        center_on_monitor(hwnd);
        ShowWindow(hwnd, SW_SHOW);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&raw mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&raw const msg);
            DispatchMessageW(&raw const msg);
        }
        let mut st = Box::from_raw(ptr);
        if let (Some(h), Some(dir)) = (st.launched.take(), st.target_dir.clone()) {
            drop(st);
            return super::run_quick_play_launch_splash(dir, h.connect_target, h.pending_recent);
        }
    }
    Ok(())
}

fn work_area() -> RECT {
    let mut work = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };
    unsafe {
        let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut work).cast(), 0);
    }
    work
}

fn fitted_client(work: &RECT, dpi: u32) -> (i32, i32) {
    let s = dpi as f32 / 96.0;
    let ww = (work.right - work.left) as f32;
    let wh = (work.bottom - work.top) as f32;
    let cw = (DEFAULT_W * s).min(ww * 0.9).max(MIN_W * s);
    let ch = (DEFAULT_H * s).min(wh * 0.9).max(MIN_H * s);
    (cw as i32, ch as i32)
}

fn initial_window_size(dpi: u32) -> (i32, i32) {
    let (cw, ch) = fitted_client(&work_area(), dpi);
    outer(cw, ch, dpi)
}

fn outer(cw: i32, ch: i32, dpi: u32) -> (i32, i32) {
    let mut r = RECT {
        left: 0,
        top: 0,
        right: cw,
        bottom: ch,
    };
    unsafe {
        AdjustWindowRectExForDpi(&raw mut r, WS_OVERLAPPEDWINDOW, 0, 0, dpi);
    }
    (r.right - r.left, r.bottom - r.top)
}

unsafe fn center_on_monitor(hwnd: HWND) {
    unsafe {
        let dpi = GetDpiForWindow(hwnd).max(96);
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(mon, &raw mut mi) == 0 {
            return;
        }
        let work = mi.rcWork;
        let (cw, ch) = fitted_client(&work, dpi);
        let (w, h) = outer(cw, ch, dpi);
        let x = work.left + ((work.right - work.left) - w).max(0) / 2;
        let y = work.top + ((work.bottom - work.top) - h).max(0) / 2;
        SetWindowPos(hwnd, null_mut(), x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let cs = &*(lparam as *const CREATESTRUCTW);
            let ptr = cs.lpCreateParams as *mut State;
            if !ptr.is_null() {
                (*ptr).hwnd = hwnd;
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
            }
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let st = &mut *ptr;
        match msg {
            WM_CREATE => {
                st.dpi = GetDpiForWindow(hwnd).max(96);
                st.start_background_work();
                let poll_ms = st
                    .alert_tracker
                    .preferences()
                    .poll_interval_secs
                    .max(30)
                    .saturating_mul(1000)
                    .min(u64::from(u32::MAX)) as u32;
                SetTimer(hwnd, TIMER_POLL, poll_ms, None);
                // A toast made before the window existed (the stale-updates warning) never went
                // through `toast()`, so nothing would time it out or clean it up.
                if !st.toasts.is_empty() {
                    SetTimer(hwnd, TIMER_TOAST, 250, None);
                }
                0
            }
            WM_DPICHANGED => {
                st.dpi = (((wparam >> 16) & 0xFFFF) as u32).max(96);
                super::apply_suggested_rect(hwnd, lparam);
                st.invalidate();
                0
            }
            WM_GETMINMAXINFO => {
                let mmi = &mut *(lparam as *mut MINMAXINFO);
                let dpi = GetDpiForWindow(hwnd).max(96);
                let s = dpi as f32 / 96.0;
                let (w, h) = outer((MIN_W * s) as i32, (MIN_H * s) as i32, dpi);
                mmi.ptMinTrackSize = POINT { x: w, y: h };
                0
            }
            WM_SIZE => {
                // Paint at once so live resizing never shows a stretched or stale frame.
                st.render();
                0
            }
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                BeginPaint(hwnd, &raw mut ps);
                st.render();
                EndPaint(hwnd, &raw const ps);
                0
            }
            WM_TIMER => {
                match wparam {
                    TIMER_CARET => {
                        if st.focus.as_ref().is_some_and(Id::is_input) {
                            st.caret_on = !st.caret_on;
                            st.invalidate();
                        } else {
                            KillTimer(hwnd, TIMER_CARET);
                        }
                    }
                    TIMER_TOAST => st.tick_toasts(),
                    TIMER_POLL => st.refresh_servers(),
                    _ => {}
                }
                0
            }
            WM_APP_REFRESH => {
                st.apply_updates();
                0
            }
            WM_APP_NEWS => {
                st.apply_news();
                0
            }
            WM_APP_BUG_REPORTS => {
                st.apply_bug_reports();
                0
            }
            WM_APP_PREFLIGHT => {
                st.apply_preflight();
                0
            }
            WM_APP_MEDIA => {
                st.apply_media();
                0
            }
            WM_APP_WHITELIST => {
                st.apply_whitelist();
                0
            }
            WM_APP_SERVER_INFO => {
                st.apply_server_info();
                0
            }
            WM_APP_PREFETCH => {
                st.apply_prefetch();
                0
            }
            WM_APP_CACHE_SCAN => {
                st.apply_cache_scan();
                0
            }
            WM_MOUSEMOVE => {
                if !st.tracking_mouse {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    TrackMouseEvent(&raw mut tme);
                    st.tracking_mouse = true;
                }
                st.mouse = st.mouse_pos(lparam);
                if st.selecting {
                    st.place_caret_from_mouse(true);
                    st.invalidate();
                }
                let hover = st.hit_at(st.mouse.0, st.mouse.1).map(|h| h.id.clone());
                if hover != st.hover {
                    st.hover = hover;
                    st.invalidate();
                }
                let (mx, my) = st.mouse;
                let over_chip = st.lang_chips.iter().position(|r| r.contains(mx, my));
                if over_chip != st.over_lang_chip {
                    st.over_lang_chip = over_chip;
                    st.invalidate();
                }
                0
            }
            WM_MOUSELEAVE => {
                st.tracking_mouse = false;
                st.mouse = (-1.0, -1.0);
                if st.hover.is_some() {
                    st.hover = None;
                    st.invalidate();
                }
                0
            }
            WM_SETCURSOR => {
                if (lparam & 0xFFFF) as u32 == HTCLIENT {
                    let mut p = POINT { x: 0, y: 0 };
                    GetCursorPos(&raw mut p);
                    ScreenToClient(hwnd, &raw mut p);
                    let s = st.scale();
                    let cursor = st.hit_at(p.x as f32 / s, p.y as f32 / s).map(|h| h.cursor);
                    let id = match cursor {
                        Some(Cursor::Hand) => IDC_HAND,
                        Some(Cursor::Text) => IDC_IBEAM,
                        None => IDC_ARROW,
                    };
                    SetCursor(LoadCursorW(null_mut(), id));
                    return 1;
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                SetFocus(hwnd);
                st.mouse = st.mouse_pos(lparam);
                st.focus_visible = false;
                let hit = st.hit_at(st.mouse.0, st.mouse.1).map(|h| h.id.clone());
                if msg == WM_LBUTTONDBLCLK {
                    match hit.clone() {
                        Some(Id::Row(i)) => {
                            if let Some(e) = st.filtered().get(i).map(|e| e.endpoint.clone()) {
                                st.connect(&e);
                            }
                            return 0;
                        }
                        Some(id) if id.is_input() => {
                            if let Some(tb) = st.focused_box() {
                                tb.select_all();
                            }
                            st.invalidate();
                            return 0;
                        }
                        _ => {}
                    }
                }
                match hit {
                    Some(id) if id.is_input() => {
                        let shift = GetKeyState(i32::from(VK_SHIFT)) < 0;
                        if st.focus.as_ref() != Some(&id) {
                            st.focus = Some(id.clone());
                            st.start_caret();
                        }
                        st.place_caret_from_mouse(shift);
                        st.selecting = true;
                        SetCapture(hwnd);
                    }
                    Some(id) => {
                        if st.focus.as_ref().is_some_and(Id::is_input) {
                            st.focus = None;
                        }
                        st.pressed = Some(id);
                        SetCapture(hwnd);
                    }
                    None => st.focus = None,
                }
                st.invalidate();
                0
            }
            WM_LBUTTONUP => {
                ReleaseCapture();
                st.selecting = false;
                st.mouse = st.mouse_pos(lparam);
                if let Some(id) = st.pressed.take() {
                    let over = st.hit_at(st.mouse.0, st.mouse.1).map(|h| h.id.clone());
                    if over.as_ref() == Some(&id) {
                        st.click(id);
                    }
                }
                st.invalidate();
                0
            }
            WM_MOUSEWHEEL => {
                let delta = f32::from(((wparam >> 16) & 0xFFFF) as u16 as i16);
                st.scroll_by(-delta / 120.0 * 110.0);
                0
            }
            WM_KEYDOWN => {
                let vk = wparam as u16;
                let ctrl = GetKeyState(i32::from(VK_CONTROL)) < 0;
                if st.focus.as_ref().is_some_and(Id::is_input) && st.on_text_key(vk) {
                    return 0;
                }
                match vk {
                    VK_TAB => st.move_focus(GetKeyState(i32::from(VK_SHIFT)) < 0),
                    VK_ESCAPE => st.on_escape(),
                    VK_RETURN => match st.focus.clone() {
                        Some(Id::DirectInput) => st.click(Id::Connect),
                        Some(Id::Search) => {}
                        Some(id) if st.focus_visible => st.click(id),
                        _ => {}
                    },
                    VK_SPACE => {
                        if let Some(id) = st.focus.clone()
                            && st.focus_visible
                            && !id.is_input()
                        {
                            st.click(id);
                        }
                    }
                    VK_F5 => st.refresh_servers(),
                    VK_UP => st.scroll_by(-64.0),
                    VK_DOWN => st.scroll_by(64.0),
                    _ if ctrl && vk == u16::from(b'F') => {
                        st.go(Page::Servers);
                        st.focus = Some(Id::Search);
                        st.search.select_all();
                        st.start_caret();
                    }
                    _ if ctrl && vk == u16::from(b'L') => st.go(Page::Direct),
                    _ => return DefWindowProcW(hwnd, msg, wparam, lparam),
                }
                0
            }
            WM_CHAR => {
                st.on_char(wparam as u32);
                0
            }
            WM_CLOSE => {
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                st.cancel_prefetch_workers();
                for t in [TIMER_CARET, TIMER_TOAST, TIMER_POLL] {
                    KillTimer(hwnd, t);
                }
                st.gfx = None;
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

/// Renders one page offscreen at `w`×`h` DIPs and `dpi` into a PNG (tests and screenshots).
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn render_offscreen_png(
    page: Page,
    detail: Option<&str>,
    entries: Vec<HubServerEntry>,
    showcase: Vec<(String, Showcase)>,
    size: (f32, f32),
    dpi: f32,
    out: &std::path::Path,
) -> Result<()> {
    render_offscreen_png_with_info(page, detail, None, entries, showcase, size, dpi, out)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn render_offscreen_png_with_info(
    page: Page,
    detail: Option<&str>,
    server_info: Option<ServerInfoState>,
    entries: Vec<HubServerEntry>,
    showcase: Vec<(String, Showcase)>,
    size: (f32, f32),
    dpi: f32,
    out: &std::path::Path,
) -> Result<()> {
    let _com = super::ComGuard::init();
    let mut st = State::new(None);
    st.target_dir = Some(PathBuf::from("K:\\Larp Game"));
    st.game_dir = Some(PathBuf::from("K:\\Games\\Americas"));
    st.preflight.is_checking = false;
    st.preflight.host_name = Some("VODKA".to_owned());
    st.preflight.installed_version = Some(env!("CARGO_PKG_VERSION").to_owned());
    for c in &mut st.preflight.checks {
        c.tone = PreflightTone::Ready;
        c.value = match c.kind {
            PreflightKind::HostRuntime => "VODKA".to_owned(),
            PreflightKind::InstallFiles => format!("v{}", env!("CARGO_PKG_VERSION")),
            PreflightKind::PipelineCache => "Warmed".to_owned(),
            PreflightKind::Updates => "Up to date".to_owned(),
        };
    }
    st.onboarding_dismissed = true;
    // The shots show the notes shipped in this build, not whatever this PC has cached.
    st.news = NewsFeed::builtin_fallback();
    st.entries = entries;
    st.refreshed_once = true;
    st.showcase = showcase
        .into_iter()
        .map(|(k, v)| (canonical_endpoint_key(&k), v))
        .collect();
    st.page = page;
    st.detail = detail.map(str::to_owned);
    if let (Some(ep), Some(state)) = (detail, server_info) {
        st.server_info = Some(ServerInfoLoad {
            endpoint: ep.to_owned(),
            state,
        });
    }
    if page == Page::Direct {
        st.direct = TextBox::new("harbor.example.net:30120");
    }
    let mut g = Gfx::new().map_err(|e| anyhow::anyhow!("{e}"))?;
    let s = dpi / 96.0;
    let bmp = g
        .offscreen_target((size.0 * s) as u32, (size.1 * s) as u32, dpi)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    st.hero = g.load_image(HERO_JPG, 0);
    st.size = size;
    for _ in 0..60 {
        st.last_frame = Some(Instant::now() - Duration::from_millis(40));
        st.paint_frame(&mut g);
        g.end().map_err(|e| anyhow::anyhow!("{e}"))?;
    }
    g.save_png(&bmp, out).map_err(|e| anyhow::anyhow!("{e}"))
}

#[cfg(test)]
mod render_tests {
    use super::*;

    fn entry(name: &str, ep: &str, p: (u16, u16), ping: u32, tags: &[&str]) -> HubServerEntry {
        HubServerEntry {
            listed: true,
            name: name.to_owned(),
            endpoint: ep.to_owned(),
            players: Some(p),
            ping_ms: Some(ping),
            online: Some(true),
            tags: tags.iter().map(|t| (*t).to_owned()).collect(),
            gamemode: tags.first().map(|t| (*t).to_owned()).unwrap_or_default(),
            ..Default::default()
        }
    }

    fn sample() -> Vec<HubServerEntry> {
        let mut a = entry(
            "Harbor City RP",
            "harbor.example.net:30120",
            (48, 64),
            24,
            &[
                "roleplay",
                "whitelisted",
                "voice",
                "signed-resources",
                "assets-mb:18.4",
            ],
        );
        a.server_id = "harbor-city-rp-ed25519".to_owned();
        a.locale = Some("pt-BR".to_owned());
        a.favorite = true;
        a.last_connected_unix = 1_765_600_000;
        let mut b = entry(
            "Coastline Drift & Freeroam",
            "drift.example.net:30120",
            (29, 64),
            36,
            &["freeroam", "drift"],
        );
        b.last_connected_unix = 1_765_500_000;
        b.locale = Some("pl-PL".to_owned());
        let c = entry(
            "Starfish Island Racing",
            "race.example.net:30120",
            (18, 32),
            48,
            &["racing"],
        );
        let mut d = entry(
            "Vice Metro Sandbox",
            "sandbox.example.net:30120",
            (14, 48),
            92,
            &["sandbox", "stunts"],
        );
        d.locale = Some("en".to_owned());
        let mut e = entry("Local Dev Lobby", "192.168.1.20:30120", (3, 16), 4, &[]);
        e.lan = true;
        e.listed = false;
        let f = entry(
            "Midnight Cruisers EU",
            "cruise.example.net:30120",
            (61, 64),
            142,
            &["cruising", "car meets"],
        );
        vec![a, b, c, d, e, f]
    }

    /// Renders every launcher page at 100%, 125%, 150% and 200% Windows scaling with the DPI
    /// forced on the offscreen target (the monitor's own DPI is never read), and checks each
    /// frame comes out at the full physical size. Set LAUNCHER_SHOTS to keep the PNGs.
    #[test]
    fn launcher_pages_render_at_every_scaling() {
        let keep = std::env::var_os("LAUNCHER_SHOTS").map(PathBuf::from);
        let out = keep.clone().unwrap_or_else(|| {
            std::env::temp_dir().join(format!("americasm-launcher-dpi-{}", std::process::id()))
        });
        std::fs::create_dir_all(&out).unwrap();
        let showcase = vec![(
            "harbor.example.net:30120".to_owned(),
            Showcase {
                description: Some("A grounded roleplay city with weekly events.".to_owned()),
                website: Some("https://harbor.example.net".to_owned()),
                discord: Some("https://discord.gg/example".to_owned()),
                ..Default::default()
            },
        )];
        for (dpi, pct) in [(96.0_f32, 100), (120.0, 125), (144.0, 150), (192.0, 200)] {
            // The tall Home and Detail frames show everything below the fold too
            // (the patch notes and the whole server-info panel).
            for (page, name, size) in [
                (Page::Home, "home", (1280.0_f32, 800.0_f32)),
                (Page::Servers, "servers", (1280.0, 800.0)),
                (Page::Detail, "detail", (1280.0, 800.0)),
                (Page::Direct, "direct", (1280.0, 800.0)),
                (Page::Settings, "settings", (1280.0, 800.0)),
                (Page::Home, "home-full", (1280.0, 2000.0)),
                (Page::Detail, "detail-full", (1280.0, 1400.0)),
            ] {
                let path = out.join(format!("launcher-{name}-{pct}pct.png"));
                render_offscreen_png(
                    page,
                    Some("harbor.example.net:30120"),
                    sample(),
                    showcase.clone(),
                    size,
                    dpi,
                    &path,
                )
                .unwrap();
                let png = std::fs::read(&path).unwrap();
                assert_eq!(&png[1..4], b"PNG", "{name} at {pct}%");
                let dim = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().unwrap());
                let s = dpi / 96.0;
                assert_eq!(
                    (dim(16), dim(20)),
                    ((size.0 * s) as u32, (size.1 * s) as u32),
                    "{name} at {pct}% is not drawn at full resolution"
                );
                assert!(png.len() > 20_000, "{name} at {pct}% looks empty");
            }
        }
        if keep.is_none() {
            let _ = std::fs::remove_dir_all(&out);
        }
    }

    #[test]
    #[ignore = "writes screenshots; run with --ignored"]
    fn render_all_pages() {
        let out = std::env::var("LAUNCHER_SHOTS")
            .unwrap_or_else(|_| std::env::temp_dir().display().to_string());
        let _ = std::fs::create_dir_all(&out);
        let showcase = vec![
            (
                "harbor.example.net:30120".to_owned(),
                Showcase {
                    description: Some("A grounded roleplay city with active departments, player-run businesses and weekly events across the bay. Built-in proximity voice and crew radio.".to_owned()),
                    website: Some("https://harbor.example.net".to_owned()),
                    discord: Some("https://discord.gg/example".to_owned()),
                    ..Default::default()
                },
            ),
            (
                "drift.example.net:30120".to_owned(),
                Showcase {
                    description: Some("Tandem causeway drifting, custom handling presets, and open freeroam meets with zero griefing.".to_owned()),
                    website: Some("https://drift.example.net".to_owned()),
                    ..Default::default()
                },
            ),
            (
                "cruise.example.net:30120".to_owned(),
                Showcase {
                    description: Some("Evening highway cruises, coastal car shows, and clean freeroam sessions across the map.".to_owned()),
                    discord: Some("https://discord.gg/cruisers".to_owned()),
                    ..Default::default()
                },
            ),
        ];
        for (dpi, sz, tag) in [
            (96.0, (1280.0, 800.0), "1x"),
            (144.0, (1280.0, 800.0), "15x"),
            (192.0, (1280.0, 800.0), "2x"),
            (96.0, (960.0, 620.0), "small"),
            (96.0, (1920.0, 1040.0), "big"),
        ] {
            for (page, name) in [
                (Page::Home, "home"),
                (Page::Servers, "servers"),
                (Page::Detail, "detail"),
                (Page::Direct, "direct"),
                (Page::Settings, "settings"),
            ] {
                let path = std::path::Path::new(&out).join(format!("{name}_{tag}.png"));
                render_offscreen_png(
                    page,
                    Some("harbor.example.net:30120"),
                    sample(),
                    showcase.clone(),
                    sz,
                    dpi,
                    &path,
                )
                .unwrap();
            }
            let info_path = std::path::Path::new(&out).join(format!("detail_info_{tag}.png"));
            render_offscreen_png_with_info(
                Page::Detail,
                Some("harbor.example.net:30120"),
                Some(ServerInfoState::Ready(Box::new(sample_detail()))),
                sample(),
                showcase.clone(),
                sz,
                dpi,
                &info_path,
            )
            .unwrap();
        }
        // Also capture the 3-step onboarding card in 1/3 wide, 3/3 All-set wide, and 1/3 stacked narrow views.
        let _com = crate::gui::ComGuard::init();
        for (name, sz, all_set) in [
            ("home_onboarding_1x.png", (1280.0, 920.0), false),
            ("home_onboarding_allset_1x.png", (1280.0, 920.0), true),
            ("home_narrow.png", (700.0, 1080.0), false),
        ] {
            let mut st = State::new(None);
            st.target_dir = Some(PathBuf::from("K:\\Vodka"));
            st.game_dir = all_set.then(|| PathBuf::from("K:\\Games\\Americas"));
            st.preflight.is_checking = false;
            st.preflight.host_name = Some("VODKA".to_owned());
            st.preflight.installed_version = all_set.then(|| "2.0.0".to_owned());
            st.onboarding_dismissed = false;
            st.onboarding_active = true;
            st.entries = sample();
            st.refreshed_once = true;
            st.page = Page::Home;
            st.size = sz;
            let mut g = Gfx::new().unwrap();
            let bmp = g.offscreen_target(sz.0 as u32, sz.1 as u32, 96.0).unwrap();
            st.hero = g.load_image(HERO_JPG, 0);
            for _ in 0..40 {
                st.last_frame = Some(Instant::now() - Duration::from_millis(40));
                st.paint_frame(&mut g);
                g.end().unwrap();
            }
            g.save_png(&bmp, &std::path::Path::new(&out).join(name))
                .unwrap();
        }
    }

    #[test]
    fn f05_toggle_favorite_arms_disarms_alerts_and_dismiss_clears_watch() {
        let dir = std::env::temp_dir().join(format!(
            "americasm_d2d_f05_{}_{}",
            std::process::id(),
            now_unix()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let data_mp = dir.join("data-mp");
        std::fs::create_dir_all(&data_mp).unwrap();
        let ks_path = data_mp.join("known_servers.json");
        let alerts_path = data_mp.join("availability_alerts.json");

        let mut st = State::new(None);
        st.known_servers_path = Some(ks_path.clone());
        st.alerts_config_path = Some(alerts_path.clone());
        let mut srv = entry(
            "Sunset Coast RP",
            "sunset.example.net:30120",
            (64, 64),
            28,
            &["roleplay"],
        );
        srv.online = Some(false);
        srv.players = None;
        st.entries = vec![srv];

        // 1. Toggling favorite ON arms the F05 availability alert watch and persists config.
        st.toggle_favorite("sunset.example.net:30120");
        assert!(st.entries[0].favorite);
        assert!(
            st.alert_tracker
                .watch_rule("sunset.example.net:30120")
                .is_some(),
            "favoriting a server must arm F05 availability alert watch"
        );
        assert!(
            alerts_path.is_file(),
            "arming F05 watch must persist availability_alerts.json"
        );

        // 2. Refresh observes offline baseline -> 2 consecutive online refresh cycles -> emits alert.
        let offline = Update::Status(vec![Err("sunset.example.net:30120".to_owned())]);
        let _ = st.alert_tracker.ingest_refresh_update(&offline, 1_765_700_000);
        let _ = st.alert_tracker.ingest_refresh_update(&Update::Finished, 1_765_700_001);
        let online = Update::Status(vec![Ok(americasm_installer::HubPingResult {
            endpoint: "sunset.example.net:30120".to_owned(),
            rtt_ms: 28,
            server_name: Some("Sunset Coast RP".to_owned()),
            player_count: 40,
            max_players: 64,
        })]);
        let mut emitted = st
            .alert_tracker
            .ingest_refresh_update(&online, 1_765_700_030);
        let _ = st.alert_tracker.ingest_refresh_update(&Update::Finished, 1_765_700_031);
        if emitted.is_empty() {
            emitted = st
                .alert_tracker
                .ingest_refresh_update(&online, 1_765_700_060);
            let _ = st.alert_tracker.ingest_refresh_update(&Update::Finished, 1_765_700_061);
        }
        assert_eq!(emitted.len(), 1, "coming online must emit 1 F05 alert");
        let alert_id = emitted[0].alert_id;
        assert_eq!(st.alert_tracker.active_alerts().len(), 1);

        // 3. Clicking AlertJoin enters 2-step confirmation; AlertCancel cancels cleanly.
        st.click(Id::AlertJoin(alert_id));
        assert!(st.pending_alert_join.is_some());
        st.click(Id::AlertCancel(alert_id));
        assert!(st.pending_alert_join.is_none());

        // 4. Clicking AlertDismiss removes the active alert & persists cleanly.
        st.click(Id::AlertDismiss(alert_id));
        assert!(st.alert_tracker.active_alerts().is_empty());

        // 5. Toggling favorite OFF disarms the F05 watch.
        st.toggle_favorite("sunset.example.net:30120");
        assert!(!st.entries[0].favorite);
        assert!(
            st.alert_tracker
                .watch_rule("sunset.example.net:30120")
                .is_none(),
            "unfavoriting a server must disarm F05 availability alert watch"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn f02_whitelist_apply_detection_validation_state_machine_and_render() {
        use americasm_browser::ApplicationFormField;

        // 1. Tag detection: whitelisted-only keeps website/Discord fallback; `whitelist-apps` opts in.
        let fallback_only = entry(
            "Classic Whitelist",
            "classic.example.net:30120",
            (20, 64),
            30,
            &["roleplay", "whitelisted"],
        );
        assert!(!server_supports_in_launcher_apply(&fallback_only));

        let in_launcher = entry(
            "Harbor City RP",
            "harbor.example.net:30120",
            (48, 64),
            24,
            &["roleplay", "whitelisted", "whitelist-apps"],
        );
        assert!(server_supports_in_launcher_apply(&in_launcher));
        assert_eq!(
            whitelist_base_url_for_endpoint("harbor.example.net:30120").as_deref(),
            Some("http://harbor.example.net:30122")
        );

        // 2. Form validation + Select/Checkbox toggles + Apply/Status/Withdraw event transitions.
        let mut st = State::new(None);
        st.entries = vec![in_launcher.clone()];
        st.open_detail("harbor.example.net:30120");
        assert!(matches!(
            st.whitelist.as_ref().map(|w| &w.phase),
            Some(WhitelistPhase::Loading)
        ));

        let form = ApplicationFormSpec {
            server_id: "harbor-city-rp".to_owned(),
            server_name: "Harbor City RP".to_owned(),
            enabled: true,
            intro_text: "Tell us about your character concept.".to_owned(),
            cooldown_secs: 3600,
            expiry_secs: 604_800,
            fields: vec![
                ApplicationFormField {
                    id: "character".to_owned(),
                    label: "Character Bio".to_owned(),
                    field_type: FormFieldType::LongText,
                    required: true,
                    max_len: 500,
                    options: Vec::new(),
                    placeholder: "Who are you playing?".to_owned(),
                    help_text: String::new(),
                },
                ApplicationFormField {
                    id: "role".to_owned(),
                    label: "Preferred Role".to_owned(),
                    field_type: FormFieldType::Select,
                    required: true,
                    max_len: 64,
                    options: vec!["Civilian".to_owned(), "EMS".to_owned(), "PD".to_owned()],
                    placeholder: String::new(),
                    help_text: String::new(),
                },
                ApplicationFormField {
                    id: "rules".to_owned(),
                    label: "I agree to server rules".to_owned(),
                    field_type: FormFieldType::Checkbox,
                    required: true,
                    max_len: 16,
                    options: Vec::new(),
                    placeholder: String::new(),
                    help_text: String::new(),
                },
            ],
        };
        st.whitelist_tx
            .send(WhitelistEvent::Loaded {
                endpoint: "harbor.example.net:30120".to_owned(),
                result: Ok(Box::new((form.clone(), None))),
            })
            .unwrap();
        st.apply_whitelist();

        // Open form -> missing required text & checkbox rejected cleanly.
        st.click(Id::WhitelistToggleForm);
        assert!(st.validate_whitelist_form().is_err());

        // Fill text, cycle Select option ("Civilian" -> "EMS"), check rules checkbox -> valid!
        if let Some(panel) = st.whitelist.as_mut() {
            panel.display_name = TextBox::new("Alex Rivera");
            if let Some(WhitelistAnswer::Text(tb)) = panel.answers.get_mut(0) {
                tb.set("Paramedic transferring from the mainland.");
            }
        }
        st.click(Id::WhitelistOptionField(1));
        st.click(Id::WhitelistOptionField(2));
        let (sid, name, answers) = st.validate_whitelist_form().expect("valid form answers");
        assert_eq!(sid, "harbor-city-rp");
        assert_eq!(name, "Alex Rivera");
        assert_eq!(answers[1].value, "EMS");
        assert_eq!(answers[2].value, "true");

        // Paint the Detail page with the open inline Whitelist Application form scrolled into view.
        let _com = crate::gui::ComGuard::init();
        let mut g = Gfx::new().unwrap();
        let _bmp = g.offscreen_target(1280, 1280, 96.0).unwrap();
        st.size = (1280.0, 1280.0);
        st.scroll.insert(Page::Detail, (480.0, 480.0));
        st.last_frame = Some(Instant::now() - Duration::from_millis(16));
        st.paint_frame(&mut g);
        g.end().unwrap();
        assert!(st.hits.iter().any(|h| h.id == Id::WhitelistSubmit));
        assert!(st.hits.iter().any(|h| h.id == Id::WhitelistDisplayName));
        assert!(st.hits.iter().any(|h| h.id == Id::WhitelistTextField(0)));
        assert!(st.hits.iter().any(|h| h.id == Id::WhitelistOptionField(1)));
        assert!(st.hits.iter().any(|h| h.id == Id::WhitelistOptionField(2)));

        // Simulated Submitted -> Pending -> Withdrawn transitions update status cleanly.
        let pending = BrowserApplicationRecord {
            application_id: "app-001".to_owned(),
            server_id: "harbor-city-rp".to_owned(),
            identity_id: "cta:0123456789abcdef0123456789abcdef".to_owned(),
            display_name: "Alex Rivera".to_owned(),
            status: ApplicationStatus::Pending,
            expired: false,
            submitted_at_unix: 1_765_700_000,
            updated_at_unix: 1_765_700_000,
            expires_at_unix: Some(1_766_304_800),
            decided_at_unix: None,
            decision_note: String::new(),
            revision: 1,
            answers: answers.clone(),
        };
        st.whitelist_tx
            .send(WhitelistEvent::Submitted {
                endpoint: "harbor.example.net:30120".to_owned(),
                result: Ok(Box::new(pending.clone())),
            })
            .unwrap();
        st.apply_whitelist();
        assert_eq!(
            st.whitelist
                .as_ref()
                .and_then(WhitelistPanel::active_application)
                .map(|a| a.status),
            Some(ApplicationStatus::Pending)
        );

        let mut withdrawn = pending;
        withdrawn.status = ApplicationStatus::Withdrawn;
        st.whitelist_tx
            .send(WhitelistEvent::Withdrawn {
                endpoint: "harbor.example.net:30120".to_owned(),
                result: Ok(Box::new(withdrawn)),
            })
            .unwrap();
        st.apply_whitelist();
        assert_eq!(
            st.whitelist
                .as_ref()
                .and_then(WhitelistPanel::active_application)
                .map(|a| a.status),
            Some(ApplicationStatus::Withdrawn)
        );
    }

    #[test]
    fn change_folder_updates_target_persists_and_toasts_for_fresh_and_installed_dirs() {
        let root = std::env::temp_dir().join(format!(
            "americasm-change-folder-test-{}-{}",
            std::process::id(),
            now_unix()
        ));
        let fresh_dir = root.join("vodka-fresh");
        let installed_dir = root.join("vodka-installed");
        let appdata_root = root.join("appdata-root");
        let saved_path_file = root.join("install_path.txt");
        std::fs::create_dir_all(&fresh_dir).unwrap();
        std::fs::create_dir_all(installed_dir.join(americasm_installer::MODS_SUBDIR)).unwrap();
        std::fs::write(
            installed_dir
                .join(americasm_installer::MODS_SUBDIR)
                .join(americasm_installer::ASI_FILENAME),
            b"stub-asi",
        )
        .unwrap();
        let layout = AppDataLayout::from_root(&appdata_root);

        let mut st = State::new(None);

        // Selecting an uninstalled folder persists both paths and prompts Verify & repair.
        st.apply_selected_folder_with(
            fresh_dir.clone(),
            Some(&saved_path_file),
            Some(&layout),
        );
        assert_eq!(st.target_dir(), Some(fresh_dir.as_path()));
        assert_eq!(load_saved_install_path(&saved_path_file), Some(fresh_dir.clone()));
        assert_eq!(
            read_appdata_launcher_config(&layout)
                .unwrap()
                .target_runtime_dir,
            Some(fresh_dir.clone())
        );
        assert!(st.preflight_rx.is_some());
        let toast = st.toasts.last().expect("toast set for fresh folder");
        assert!(
            toast.text.contains("Verify & repair"),
            "unexpected toast: {}",
            toast.text
        );
        assert_eq!(toast.kind, ToastKind::Info);

        // Selecting an already-installed folder persists and confirms switched folder.
        st.apply_selected_folder_with(
            installed_dir.clone(),
            Some(&saved_path_file),
            Some(&layout),
        );
        assert_eq!(st.target_dir(), Some(installed_dir.as_path()));
        assert_eq!(
            load_saved_install_path(&saved_path_file),
            Some(installed_dir.clone())
        );
        assert_eq!(
            read_appdata_launcher_config(&layout)
                .unwrap()
                .target_runtime_dir,
            Some(installed_dir.clone())
        );
        let toast = st.toasts.last().expect("toast set for installed folder");
        assert!(
            toast.text.contains("Switched launcher folder"),
            "unexpected toast: {}",
            toast.text
        );
        assert_eq!(toast.kind, ToastKind::Success);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn change_game_files_validates_persists_and_paints_two_folder_rows() {
        let root = std::env::temp_dir().join(format!(
            "americasm-change-game-files-test-{}-{}",
            std::process::id(),
            now_unix()
        ));
        let host_dir = root.join("vodka");
        let game_a = root.join("game-a");
        let game_b = root.join("game-b");
        let bad_dir = root.join("not-game");
        std::fs::create_dir_all(&host_dir).unwrap();
        std::fs::create_dir_all(&game_a).unwrap();
        std::fs::create_dir_all(&game_b).unwrap();
        std::fs::create_dir_all(&bad_dir).unwrap();
        std::fs::write(
            game_a.join(americasm_installer::game_dir::GAME_EXE_FILENAME),
            b"mz",
        )
        .unwrap();
        std::fs::write(
            game_b.join(americasm_installer::game_dir::GAME_EXE_FILENAME),
            b"mz",
        )
        .unwrap();

        let mut st = State::new(None);
        st.target_dir = Some(host_dir.clone());
        st.game_dir = None;

        // Invalid folder (missing game_scarlett_master.exe) is rejected without writing.
        assert!(!st.apply_selected_game_dir(bad_dir));
        assert_eq!(st.game_dir(), None);
        assert_eq!(inspect_game_dir_file(&host_dir), GameDirFile::Missing);
        let toast = st.toasts.last().expect("error toast set");
        assert!(toast.text.contains("game_scarlett_master.exe"));
        assert_eq!(toast.kind, ToastKind::Error);

        // Valid folder persists <target_dir>\game-dir.txt and updates state.
        assert!(st.apply_selected_game_dir(game_a.clone()));
        assert_eq!(st.game_dir(), Some(game_a.as_path()));
        assert_eq!(
            inspect_game_dir_file(&host_dir),
            GameDirFile::Valid(game_a.clone())
        );
        let toast = st.toasts.last().expect("success toast set");
        assert_eq!(toast.text, "Game files folder saved.");
        assert_eq!(toast.kind, ToastKind::Success);

        // Replacing with a second valid folder overwrites cleanly via atomic repair + backup.
        assert!(st.apply_selected_game_dir(game_b.clone()));
        assert_eq!(st.game_dir(), Some(game_b.as_path()));
        assert_eq!(
            inspect_game_dir_file(&host_dir),
            GameDirFile::Valid(game_b.clone())
        );

        // Settings page paints both Launcher folder and Game files folder Change buttons.
        let _com = crate::gui::ComGuard::init();
        let mut g = Gfx::new().unwrap();
        let _bmp = g.offscreen_target(1280, 800, 96.0).unwrap();
        st.size = (1280.0, 800.0);
        st.page = Page::Settings;
        st.last_frame = Some(Instant::now() - Duration::from_millis(16));
        st.paint_frame(&mut g);
        g.end().unwrap();
        assert!(st.hits.iter().any(|h| h.id == Id::ChangeFolder));
        assert!(st.hits.iter().any(|h| h.id == Id::ChangeGameFiles));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn onboarding_card_visibility_persistence_and_setup_guide_reopen() {
        let root = std::env::temp_dir().join(format!(
            "americasm-onboarding-test-{}-{}",
            std::process::id(),
            now_unix()
        ));
        let layout = AppDataLayout::from_root(root.join("AmericasM"));

        let mut st = State::new(None);
        st.target_dir = Some(PathBuf::from(r"K:\Vodka"));
        st.game_dir = None;
        st.onboarding_dismissed = false;
        st.onboarding_active = false;
        st.force_show_onboarding = false;

        // While preflight is still checking, onboarding card stays hidden.
        st.preflight.is_checking = true;
        assert!(!st.show_onboarding_card());

        // Once preflight finishes with incomplete steps (1/3 done), card is shown & session is active.
        st.preflight.is_checking = false;
        st.preflight.host_name = Some("VODKA".to_owned());
        st.preflight.installed_version = None;
        st.onboarding_active = true;
        assert_eq!(st.onboarding_steps(), (true, false, false));
        assert!(st.show_onboarding_card());

        // Paint Home at wide (3-column) and narrow (stacked) widths -> all step CTAs & Dismiss hit-test cleanly.
        let _com = crate::gui::ComGuard::init();
        let mut g = Gfx::new().unwrap();
        for sz in [(1280.0, 920.0), (700.0, 1080.0)] {
            let _bmp = g.offscreen_target(sz.0 as u32, sz.1 as u32, 96.0).unwrap();
            st.size = sz;
            st.page = Page::Home;
            st.last_frame = Some(Instant::now() - Duration::from_millis(16));
            st.paint_frame(&mut g);
            g.end().unwrap();
            assert!(st.hits.iter().any(|h| h.id == Id::DismissOnboarding));
            assert!(st.hits.iter().any(|h| h.id == Id::ChangeFolder));
            assert!(st.hits.iter().any(|h| h.id == Id::ChangeGameFiles));
            assert!(st.hits.iter().any(|h| h.id == Id::Repair));
        }

        // Completing step 2 & 3 during an active onboarding session MUST NOT auto-vanish the card;
        // it stays visible showing "All set · 3 of 3" + Continue until explicitly clicked.
        st.game_dir = Some(PathBuf::from(r"K:\Games\Americas"));
        st.preflight.installed_version = Some("2.0.0".to_owned());
        assert_eq!(st.onboarding_steps(), (true, true, true));
        assert!(
            st.show_onboarding_card(),
            "card must stay visible for Continue confirmation when 3/3 finishes during session"
        );

        // Clicking Continue/Dismiss closes the card & persists onboarding_dismissed=true.
        st.onboarding_active = false;
        st.persist_onboarding_dismissed_with(Some(&layout));
        assert!(!st.show_onboarding_card());
        assert!(
            read_appdata_launcher_config(&layout)
                .unwrap()
                .onboarding_dismissed
        );

        // Clicking ShowSetupGuide from Settings re-opens Home with the 3/3 card!
        st.page = Page::Settings;
        st.click(Id::ShowSetupGuide);
        assert_eq!(st.page, Page::Home);
        assert!(st.show_onboarding_card());

        // Settings page paints the Setup guide button in Help.
        st.page = Page::Settings;
        let _bmp = g.offscreen_target(1280, 1400, 96.0).unwrap();
        st.size = (1280.0, 1400.0);
        st.scroll.insert(Page::Settings, (0.0, 0.0));
        st.last_frame = Some(Instant::now() - Duration::from_millis(16));
        st.paint_frame(&mut g);
        g.end().unwrap();
        assert!(st.hits.iter().any(|h| h.id == Id::ShowSetupGuide));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_launcher_opens_on_the_server_list_once_setup_is_done() {
        assert_eq!(start_page(true), Page::Servers);
        // The setup checklist is on Home.
        assert_eq!(start_page(false), Page::Home);
    }

    #[test]
    fn l10_detail_page_renders_trust_badges_and_local_delta_mb_preview() {
        use americasm_installer::hub::trust::{
            AdvertisedAssetEntry, ServerTrustBadges, TrustBadgeKind,
        };

        let dir = std::env::temp_dir().join(format!(
            "americasm_l10_detail_{}_{}",
            std::process::id(),
            now_unix()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let cache_dir = dir.join("data-mp").join("resource-cache");
        std::fs::create_dir_all(&cache_dir).unwrap();

        let cached_blob = vec![0x42u8; 4 * 1024 * 1024]; // 4 MiB already cached
        let cached_hash = blake3::hash(&cached_blob).to_hex().to_string();
        std::fs::write(cache_dir.join(&cached_hash), &cached_blob).unwrap();

        let missing_hash = blake3::hash(b"remote-only-pack").to_hex().to_string();

        let mut st = State::new(None);
        st.prefetch_allow_loopback_test = true;
        st.resource_cache_dir = Some(cache_dir.clone());
        let mut srv = entry(
            "Harbor City RP",
            "harbor.example.net:30120",
            (48, 64),
            24,
            &["roleplay", "signed-resources"],
        );
        srv.server_id = "harbor-ed25519-verified".to_owned();
        st.entries = vec![srv.clone()];
        st.asset_manifests.insert(
            canonical_endpoint_key(&srv.endpoint),
            ServerAssetPreviewSource::Manifest(vec![
                AdvertisedAssetEntry {
                    blake3_hex: cached_hash.clone(),
                    size_bytes: cached_blob.len() as u64,
                },
                AdvertisedAssetEntry {
                    blake3_hex: missing_hash.clone(),
                    size_bytes: 6 * 1024 * 1024, // 6 MiB missing
                },
            ]),
        );

        st.open_detail(&srv.endpoint);
        for _ in 0..50 {
            st.apply_cache_scan();
            if st
                .delta_preview_for(&srv)
                .is_some_and(|p| p.cached_bytes > 0)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        // Trust badges reflect Ed25519 masterlist identity + signed resources.
        let trust = ServerTrustBadges::from_entry(&srv);
        assert!(trust.verified_identity);
        assert!(trust.signed_resources);
        assert_eq!(
            trust.badges().iter().map(|b| b.kind).collect::<Vec<_>>(),
            vec![
                TrustBadgeKind::VerifiedIdentity,
                TrustBadgeKind::SignedResources
            ]
        );

        // Partial cache -> "~6.0 MB to download".
        let preview = st.delta_preview_for(&srv).expect("delta preview");
        assert_eq!(preview.cached_bytes, 4 * 1024 * 1024);
        assert_eq!(preview.delta_bytes, 6 * 1024 * 1024);
        assert_eq!(preview.label(), "~6.0 MB to download");

        // Paint Detail page offscreen at 1280x800 to confirm zero layout/paint issues.
        let _com = crate::gui::ComGuard::init();
        let mut g = Gfx::new().unwrap();
        let _bmp = g.offscreen_target(1280, 800, 96.0).unwrap();
        st.size = (1280.0, 800.0);
        st.last_frame = Some(Instant::now() - Duration::from_millis(16));
        st.paint_frame(&mut g);
        g.end().unwrap();

        // Now cache the remaining file -> "Instant join (cached)".
        let missing_blob = vec![0x77u8; 6 * 1024 * 1024];
        std::fs::write(cache_dir.join(&missing_hash), &missing_blob).unwrap();
        st.refresh_local_resource_cache();
        let instant = st.delta_preview_for(&srv).expect("instant preview");
        assert!(instant.is_instant());
        assert_eq!(instant.label(), "Instant join (cached)");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn l4a_explicit_predownload_button_updates_progress_and_cached_state_without_hover_download() {
        use americasm_installer::hub::trust::{AdvertisedAssetEntry, parse_masterlist_trust_json};
        use americasm_installer::prefetch::PrefetchAssetSpec;
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let blob_a = vec![0x33u8; 32_768];
        let blob_b = vec![0x66u8; 32_768];
        let hash_a = blake3::hash(&blob_a).to_hex().to_string();
        let hash_b = blake3::hash(&blob_b).to_hex().to_string();
        let path_a = format!("/assets/{hash_a}");
        let path_b = format!("/assets/{hash_b}");
        let mut map = HashMap::new();
        map.insert(path_a.clone(), blob_a.clone());
        map.insert(path_b.clone(), blob_b.clone());

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let srv_addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let map = Arc::new(map);
        let srv_handle = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let map = map.clone();
                        let stop = stop_bg.clone();
                        std::thread::spawn(move || {
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(150)));
                            let mut buf = Vec::new();
                            let mut tmp = [0u8; 1024];
                            while !stop.load(Ordering::Relaxed) {
                                let hdr_end = loop {
                                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                                    {
                                        break Some(pos);
                                    }
                                    match stream.read(&mut tmp) {
                                        Ok(0) => break None,
                                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                        Err(_) => break None,
                                    }
                                };
                                let Some(hdr_end) = hdr_end else { break };
                                let head = String::from_utf8_lossy(&buf[..hdr_end]).into_owned();
                                buf.drain(..hdr_end + 4);
                                let req_path = head
                                    .lines()
                                    .next()
                                    .and_then(|l| l.split_whitespace().nth(1))
                                    .unwrap_or("");
                                if let Some(data) = map.get(req_path) {
                                    let resp = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                                        data.len()
                                    );
                                    if stream.write_all(resp.as_bytes()).is_err()
                                        || stream.write_all(data).is_err()
                                    {
                                        break;
                                    }
                                }
                            }
                        });
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(2)),
                }
            }
        });

        let dir = std::env::temp_dir().join(format!(
            "americasm_l4a_launcher_ui_{}_{}",
            std::process::id(),
            now_unix()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let cache_dir = dir.join("data-mp").join("resource-cache");
        std::fs::create_dir_all(&cache_dir).unwrap();

        let mut st = State::new(None);
        st.prefetch_allow_loopback_test = true;
        st.resource_cache_dir = Some(cache_dir.clone());
        let mut srv = entry(
            "Sunset Coastal RP",
            "203.0.113.88:30120",
            (52, 64),
            19,
            &["roleplay"],
        );
        let v3_trust_map = parse_masterlist_trust_json(
            r#"[{"endpoint":"203.0.113.88:30120","trust":{"verified_identity":true,"signed_resources":true,"anomaly_score":0.000,"delta_manifest_bytes":65536}}]"#,
        );
        srv.apply_masterlist_trust(v3_trust_map["203.0.113.88:30120"]);
        st.entries = vec![srv.clone()];
        let ep_key = canonical_endpoint_key(&srv.endpoint);
        st.asset_manifests.insert(
            ep_key.clone(),
            ServerAssetPreviewSource::Manifest(vec![
                AdvertisedAssetEntry {
                    blake3_hex: hash_a.clone(),
                    size_bytes: blob_a.len() as u64,
                },
                AdvertisedAssetEntry {
                    blake3_hex: hash_b.clone(),
                    size_bytes: blob_b.len() as u64,
                },
            ]),
        );
        st.prefetch_specs.insert(
            ep_key,
            (
                srv_addr.to_string(),
                vec![
                    PrefetchAssetSpec {
                        blake3_hex: hash_a,
                        expected_size: blob_a.len() as u64,
                        url_path: path_a,
                    },
                    PrefetchAssetSpec {
                        blake3_hex: hash_b,
                        expected_size: blob_b.len() as u64,
                        url_path: path_b,
                    },
                ],
            ),
        );

        // Opening Detail & hovering NEVER initiates a silent prefetch!
        st.open_detail(&srv.endpoint);
        for _ in 0..50 {
            st.apply_cache_scan();
            if st
                .delta_preview_for(&srv)
                .is_some_and(|p| p.cached_bytes > 0)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(st.prefetch_state_for(&srv.endpoint), PrefetchUiState::Idle);
        assert!(!st.delta_preview_for(&srv).unwrap().is_instant());

        let _com = crate::gui::ComGuard::init();
        let mut g = Gfx::new().unwrap();
        let _bmp = g.offscreen_target(1280, 800, 96.0).unwrap();
        st.size = (1280.0, 800.0);
        st.last_frame = Some(Instant::now() - Duration::from_millis(16));
        st.paint_frame(&mut g);
        g.end().unwrap();

        let join_hit = st.hits.iter().find(|h| h.id == Id::Join).expect("Join hit").r;
        let fav_hit = st.hits.iter().find(|h| h.id == Id::Favorite).expect("Favorite hit").r;
        let pre_hit = st.hits.iter().find(|h| h.id == Id::PreDownload).expect("Pre-download hit").r;
        // Website order: Connect first, then Favorite, then Pre-download (wrapping to a new
        // row is fine), never touching.
        let before = |a: R, b: R| (a.y == b.y && a.right() < b.x) || a.bottom() < b.y;
        assert!(
            before(join_hit, fav_hit),
            "Connect must come before Favorite with gap"
        );
        assert!(
            before(fav_hit, pre_hit),
            "Favorite must come before Pre-download with gap"
        );

        // Explicit user click runs parallel prefetch and transitions to Cached!
        st.click(Id::PreDownload);
        for _ in 0..100 {
            st.apply_prefetch();
            st.apply_cache_scan();
            if matches!(st.prefetch_state_for(&srv.endpoint), PrefetchUiState::Cached { .. })
                && st.delta_preview_for(&srv).is_some_and(|p| p.is_instant())
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            st.prefetch_state_for(&srv.endpoint),
            PrefetchUiState::Cached {
                files: 2,
                total_bytes: 65_536
            }
        );
        assert!(
            st.delta_preview_for(&srv).unwrap().is_instant(),
            "after explicit Pre-download completes, local cache preview must show Instant join (cached)"
        );

        stop.store(true, Ordering::Relaxed);
        let _ = srv_handle.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r2_p1_3_predownload_button_hidden_without_published_prefetch_specs() {
        let mut st = State::new(None);
        let srv = entry(
            "Live Server Without Prefetch",
            "203.0.113.10:7777",
            (12, 64),
            24,
            &["freeroam"],
        );
        st.entries = vec![srv.clone()];
        st.open_detail(&srv.endpoint);

        let _com = crate::gui::ComGuard::init();
        let mut g = Gfx::new().unwrap();
        let _bmp = g.offscreen_target(1280, 800, 96.0).unwrap();
        st.size = (1280.0, 800.0);
        st.last_frame = Some(Instant::now() - Duration::from_millis(16));

        // Without published `prefetch_specs`, `Id::PreDownload` MUST NOT be rendered!
        assert!(!st.has_prefetch_specs(&srv.endpoint));
        st.paint_frame(&mut g);
        g.end().unwrap();
        assert!(
            st.hits.iter().any(|h| h.id == Id::Join),
            "Join button must still be present"
        );
        assert!(
            st.hits.iter().any(|h| h.id == Id::Favorite),
            "Favorite button must still be present"
        );
        assert!(
            !st.hits.iter().any(|h| h.id == Id::PreDownload),
            "Pre-download button must be hidden when server publishes no prefetch_specs"
        );

        // Once `prefetch_specs` is published for this endpoint, `Id::PreDownload` appears!
        st.prefetch_specs.insert(
            canonical_endpoint_key(&srv.endpoint),
            (
                "203.0.113.10:8080".to_owned(),
                vec![PrefetchAssetSpec {
                    blake3_hex: "0".repeat(64),
                    expected_size: 4096,
                    url_path: "/assets/a.bin".to_owned(),
                }],
            ),
        );
        assert!(st.has_prefetch_specs(&srv.endpoint));
        let _bmp2 = g.offscreen_target(1280, 800, 96.0).unwrap();
        st.paint_frame(&mut g);
        g.end().unwrap();
        assert!(
            st.hits.iter().any(|h| h.id == Id::PreDownload),
            "Pre-download button must render once server publishes prefetch_specs"
        );
    }

    #[test]
    fn server_rows_offer_join_and_favorite_inside_the_row() {
        let mut st = State::new(None);
        st.entries = sample();
        st.refreshed_once = true;
        st.onboarding_dismissed = true;
        st.page = Page::Servers;

        let _com = crate::gui::ComGuard::init();
        let mut g = Gfx::new().unwrap();
        let _bmp = g.offscreen_target(1280, 800, 96.0).unwrap();
        st.size = (1280.0, 800.0);
        for _ in 0..10 {
            st.last_frame = Some(Instant::now() - Duration::from_millis(20));
            st.paint_frame(&mut g);
            g.end().unwrap();
        }
        let find = |id: Id| st.hits.iter().find(|h| h.id == id).map(|h| h.r);
        let row = find(Id::Row(0)).expect("row 0 hit");
        let join = find(Id::RowJoin(0)).expect("Join button on row 0");
        let star = find(Id::RowStar(0)).expect("favorite star on row 0");
        for r in [join, star] {
            assert!(
                r.x >= row.x && r.right() <= row.right(),
                "{r:?} outside {row:?}"
            );
            assert!(
                r.y >= row.y && r.bottom() <= row.bottom(),
                "{r:?} outside {row:?}"
            );
        }
        assert!(join.right() < star.x, "Join sits left of the star");
        // Rows share one panel, so they touch with no gap between them.
        let next = find(Id::Row(1)).expect("row 1 hit");
        assert!((next.y - row.bottom()).abs() < 0.5);
        // Clicking the Join area hits Join, not the row behind it.
        let (cx, cy) = (join.x + join.w / 2.0, join.y + join.h / 2.0);
        assert_eq!(
            st.hit_at(cx, cy).map(|h| h.id.clone()),
            Some(Id::RowJoin(0))
        );
    }

    #[test]
    fn servers_filter_sort_and_slide_over_inspector_preserve_scroll() {
        let mut st = State::new(None);
        let mut rows = sample();
        let mut empty_srv = entry("Empty Dev Box", "empty.example.net:30120", (0, 32), 18, &["freeroam"]);
        empty_srv.online = Some(true);
        let full_srv = entry("Full RP Peak", "full.example.net:30120", (64, 64), 31, &["roleplay"]);
        rows.push(empty_srv);
        rows.push(full_srv);
        st.entries = rows;
        st.refreshed_once = true;
        st.page = Page::Servers;

        // Default sort is Players descending.
        let all = st.filtered();
        assert_eq!(all[0].name, "Full RP Peak");

        // Roleplay filter narrows to RP servers only.
        st.click(Id::Filter(1));
        let rp = st.filtered();
        assert!(rp.iter().all(|e| State::matches_filter_kind(e, ServerFilterKind::Roleplay)));
        assert_eq!(rp.len(), 2);

        // Hide Full excludes 64/64 server.
        st.click(Id::ToggleHideFull);
        assert_eq!(st.filtered().len(), 1);
        assert_eq!(st.filtered()[0].name, "Harbor City RP");

        // Switch back to All + Hide Empty excludes 0/32 server.
        st.click(Id::Filter(0));
        st.click(Id::ToggleHideFull);
        st.click(Id::ToggleHideEmpty);
        assert!(!st.filtered().iter().any(|e| e.name == "Empty Dev Box"));

        // Sort by Ping ascending puts 4 ms LAN lobby first.
        st.click(Id::Sort(1));
        assert_eq!(st.filtered()[0].name, "Local Dev Lobby");

        // Clicking a server row opens its full server page, like the website, without
        // resetting the list's scroll position.
        st.scroll.insert(Page::Servers, (120.0, 120.0));
        st.click(Id::Row(0));
        assert_eq!(st.page, Page::Detail);
        assert_eq!(st.detail.as_deref(), Some("192.168.1.20:30120"));
        assert_eq!(st.scroll.get(&Page::Servers), Some(&(120.0, 120.0)));
        // A LAN server isn't in the masterlist, so its page says nothing is shared.
        assert_eq!(
            st.server_info_for("192.168.1.20:30120"),
            Some(&ServerInfoState::NotListed)
        );

        // The page has Back, Connect, copy link, copy address and Favorite.
        let _com = crate::gui::ComGuard::init();
        let mut g = Gfx::new().unwrap();
        let _bmp = g.offscreen_target(1280, 800, 96.0).unwrap();
        st.size = (1280.0, 800.0);
        for _ in 0..30 {
            st.last_frame = Some(Instant::now() - Duration::from_millis(20));
            st.paint_frame(&mut g);
            g.end().unwrap();
        }
        for id in [
            Id::Back,
            Id::Join,
            Id::CopyJoinLink,
            Id::CopyAddr,
            Id::Favorite,
        ] {
            assert!(st.hits.iter().any(|h| h.id == id), "{id:?} missing");
        }

        // Esc goes back to the list, which keeps its scroll position.
        st.on_escape();
        assert_eq!(st.page, Page::Servers);
        assert_eq!(st.scroll.get(&Page::Servers), Some(&(120.0, 120.0)));
    }

    fn sample_detail() -> ServerDetail {
        use americasm_installer::hub::server_detail::{
            PlayerListStatus, ResourceListStatus, ServerResource,
        };
        let names = [
            "Ava", "Ben", "Cleo", "Dario", "Eli", "Fynn", "Gia", "Hugo", "Iris", "Jon",
        ];
        let res = [
            ("chat", true),
            ("dispatch", true),
            ("garages", true),
            ("housing", false),
            ("inventory", true),
            ("jobs", true),
            ("phone", true),
            ("radio", true),
            ("vehicles", true),
            ("weather", true),
        ];
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        ServerDetail {
            online: true,
            last_seen_unix: now.saturating_sub(10),
            peak_24h: Some(57),
            profile: Some("standard".to_owned()),
            player_privacy: false,
            player_status: PlayerListStatus::Synced,
            players: names.iter().map(|n| (*n).to_owned()).collect(),
            resource_status: ResourceListStatus::Synced,
            resources: res
                .iter()
                .map(|(n, started)| ServerResource {
                    name: (*n).to_owned(),
                    started: *started,
                })
                .collect(),
            synced_unix: Some(now.saturating_sub(40)),
        }
    }

    /// The server page's Back, Connect and sections stay on screen and apart at every
    /// window size and Windows scaling.
    #[test]
    fn server_page_back_and_connect_hit_test_at_every_size() {
        let _com = crate::gui::ComGuard::init();
        for (size, dpi) in [
            ((1280.0_f32, 800.0_f32), 96.0_f32),
            ((960.0, 620.0), 96.0),
            ((1920.0, 1040.0), 96.0),
            ((1280.0, 800.0), 144.0),
            ((820.0, 700.0), 120.0),
        ] {
            let mut st = State::new(None);
            st.entries = sample();
            st.refreshed_once = true;
            st.onboarding_dismissed = true;
            st.open_detail("harbor.example.net:30120");
            st.server_info = Some(ServerInfoLoad {
                endpoint: "harbor.example.net:30120".to_owned(),
                state: ServerInfoState::Ready(Box::new(sample_detail())),
            });
            let mut g = Gfx::new().unwrap();
            let s = dpi / 96.0;
            let _bmp = g
                .offscreen_target((size.0 * s) as u32, (size.1 * s) as u32, dpi)
                .unwrap();
            st.size = size;
            for _ in 0..20 {
                st.last_frame = Some(Instant::now() - Duration::from_millis(20));
                st.paint_frame(&mut g);
                g.end().unwrap();
            }
            let find = |id: Id| st.hits.iter().find(|h| h.id == id).map(|h| h.r);
            let back = find(Id::Back).expect("Back button");
            let join = find(Id::Join).expect("Connect button");
            let fav = find(Id::Favorite).expect("Favorite button");
            for r in [back, join, fav] {
                assert!(
                    r.x >= st.view.x && r.right() <= st.view.right() + 0.5,
                    "{r:?} leaves the page at {size:?}"
                );
            }
            assert!(
                back.bottom() < join.y,
                "Back sits above Connect at {size:?}"
            );
            assert!(
                join.right() <= fav.x || join.bottom() <= fav.y,
                "Connect overlaps Favorite"
            );
            let (cx, cy) = (join.x + join.w / 2.0, join.y + join.h / 2.0);
            assert_eq!(st.hit_at(cx, cy).map(|h| h.id.clone()), Some(Id::Join));
            let (bx, by) = (back.x + back.w / 2.0, back.y + back.h / 2.0);
            assert_eq!(st.hit_at(bx, by).map(|h| h.id.clone()), Some(Id::Back));
            st.click(Id::Back);
            assert_eq!(st.page, Page::Servers, "Back returns to the list");
        }
    }
}
