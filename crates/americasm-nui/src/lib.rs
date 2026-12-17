//! Zero-lag WebView2 NUI transparent overlay manager, multi-frame `__host__.html` compositor,
//! strict `https://americasm-nui.local/` virtual-host CSP enforcement, `SendNUIMessage` /
//! `RegisterNUICallback` JSON bridge, focus lease ownership, and RP-locked UI access gating.
//!
//! All core modules (`host`, `platform`, `security`, `lib`) contain **zero** `unsafe` code;
//! Windows COM / HWND FFI is strictly isolated in [`webview2`].

#![deny(unsafe_code)]

pub mod dui;
pub mod host;
pub mod platform;
pub mod proton_fallback;
pub mod security;
pub mod webview2;
pub mod workbench;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use americasm_proto::ShopKind;
pub use americasm_resources::NuiLayer;
use thiserror::Error;

pub use host::{
    HOST_SHELL_CSS, HOST_SHELL_HTML, HOST_SHELL_JS, MAX_ACTIVE_NUI_FRAMES, NUI_FRAME_LIMIT_RANGE, VirtualAssetResponse,
    VirtualHostMapper,
};
pub use platform::{
    NuiBackendMode, OverlaySurface, detect_webview2_runtime, probe_system32_dll_datafile,
};
pub use proton_fallback::{
    FallbackChatMessage, FallbackFocusLease, FallbackRenderCommand, FallbackRenderMode,
    FallbackServerEntry, FallbackToast, HostEnvSnapshot, HostRuntimeEnv, HudBanner,
    MAX_FALLBACK_BANNERS, MAX_FALLBACK_CHAT_MESSAGES, MAX_FALLBACK_SERVERS, MAX_FALLBACK_TOASTS,
    NotificationSeverity, ProtonFallbackBridge, detect_host_runtime_env,
    probe_ntdll_wine_get_version, select_fallback_render_mode,
};
pub use security::{
    MAX_NUI_MESSAGE_BYTES, NUI_REFERRER_POLICY, NUI_X_CONTENT_TYPE_OPTIONS, STRICT_NUI_CSP,
    STRICT_NUI_FRAME_CSP, STRICT_NUI_HOST_CSP, STRICT_SVG_NUI_CSP, VIRTUAL_HOST_ORIGIN,
    VIRTUAL_HOST_PREFIX, VIRTUAL_HOST_SHELL_CSS_URL, VIRTUAL_HOST_SHELL_JS_URL,
    VIRTUAL_HOST_SHELL_URL, audit_nui_asset_csp, audit_nui_asset_csp_for, contains_css_gradient,
    contains_xss_or_unsafe_script, is_first_party_resource, mime_type_for_path,
    validate_callback_name, validate_nui_json_payload, validate_nui_origin, validate_nui_url,
};
pub use webview2::{
    AssetResolver, BUG_INIT_SCRIPT, BUG_JS_CALLBACK, EdgeWebViewRuntime, MAX_RAW_INPUT_DEVICES, NuiCallbackRequest, NuiHostCmd,
    DuiStatus, css_matrix3d, drain_dui_status,
    RawInputApi, RawInputDeviceRecord, RawInputQueryResult, RawInputSnapshot, WebView2Bridge,
    WebView2Config, discover_edge_webview_runtime, is_verified_absolute_dll_path,
    is_verified_existing_dll, parse_edge_webview_semver, parse_inbound_web_message,
    restore_raw_input_with, select_best_edge_webview_runtime_in_roots, snapshot_raw_input_with,
};

/// Maximum queued outbound NUI messages before dropping oldest stale frames.
const MAX_OUTBOUND_QUEUE: usize = 256;

/// Maximum queued inbound test/headless callbacks before dropping oldest.
const MAX_INBOUND_QUEUE: usize = 128;

/// After a user `Shift+Esc`, no resource may take NUI focus back for this long.
pub const EMERGENCY_FOCUS_LOCKOUT: Duration = Duration::from_secs(10);

/// Errors returned by NUI security, multi-frame host, callback, or RP-lock guards.
#[derive(Debug, Error, Eq, PartialEq)]
pub enum NuiError {
    #[error(
        "forbidden NUI URL (only https://americasm-nui.local/<resource>/<path> allowed): '{0}'"
    )]
    ForbiddenUrl(String),
    #[error("untrusted NUI message origin '{0}' (expected https://americasm-nui.local)")]
    UntrustedOrigin(String),
    #[error("invalid NUI callback name '{0}'")]
    InvalidCallbackName(String),
    #[error("NUI message too large ({got} > {max} bytes)")]
    MessageTooLarge { got: usize, max: usize },
    #[error("invalid NUI JSON payload: {0}")]
    InvalidPayload(String),
    #[error("strict CSP violation in '{file}': {reason}")]
    CspViolation { file: String, reason: String },
    #[error("NUI asset not found or not a FileKind::NuiFile: '{0}'")]
    AssetNotFound(String),
    #[error("BLAKE3 integrity mismatch for '{path}' (expected {expected}, got {actual})")]
    IntegrityMismatch {
        path: String,
        expected: String,
        actual: String,
    },
    #[error("unknown NUI callback '{0}'")]
    UnknownCallback(String),
    #[error("RP-locked UI action denied: {0}")]
    RpPolicyDenied(String),
    #[error("maximum active NUI frames ({max}) exceeded")]
    FrameLimitExceeded { max: usize },
    #[error("NUI frame URL resource '{actual}' does not match owning resource '{expected}'")]
    ResourceMismatch { expected: String, actual: String },
}

/// Active high-level overlay view tracked by [`NuiManager`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum ActiveNuiView {
    #[default]
    None,
    LoadingScreen,
    ServerBrowser,
    Chat,
    Scoreboard,
    CharacterCreator,
    ClothingShop,
    BarberShop,
}

/// Focus & input routing state (`SetNuiFocus(has_focus, has_cursor)` + `SetNuiFocusKeepInput`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct NuiFocusState {
    pub has_focus: bool,
    pub has_cursor: bool,
    pub keep_input: bool,
    pub visible: bool,
    pub active_view: ActiveNuiView,
}

impl NuiFocusState {
    pub const fn should_route_keyboard_to_nui(self) -> bool {
        self.visible && self.has_focus
    }

    pub const fn should_route_mouse_to_nui(self) -> bool {
        self.visible && self.has_focus && self.has_cursor
    }

    pub const fn should_pass_input_to_game(self) -> bool {
        !self.should_route_keyboard_to_nui() || self.keep_input
    }
}

/// Server-authoritative RP UI permissions synced from `ClientTransport`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RpUiPolicyState {
    /// True once the server confirms this Ed25519 `cta:` identity has permanently locked its character.
    pub character_locked: bool,
    /// Server-verified shop zone the player is currently standing inside (if any).
    pub active_shop_zone: Option<(String, ShopKind)>,
}

/// Metadata for a mounted resource NUI `<iframe>` inside `__host__.html`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MountedNuiFrame {
    pub resource: String,
    pub url: String,
    pub layer: NuiLayer,
    pub z_index: u32,
    pub rev: u64,
}

/// Callback handler signature for `RegisterNuiCallback`.
pub type NuiCallbackFn = Arc<dyn Fn(&str) -> Result<String, NuiError> + Send + Sync>;

/// Per-server WebView2 user-data folder `<nui_cache_root>\srv-<16 hex>` so `localStorage`,
/// IndexedDB, cookies and autofill written by one server's NUI are never visible to another.
pub fn nui_profile_dir_for_server(nui_cache_root: &Path, server_endpoint: &str) -> PathBuf {
    let key = server_endpoint.trim().to_ascii_lowercase();
    let hex = blake3::hash(key.as_bytes()).to_hex().to_string();
    nui_cache_root.join(format!("srv-{}", &hex[..16]))
}

/// Metadata for a single active DUI iframe tracked by [`NuiManager`] so DUIs created before
/// WebView2 attaches (or across detach/re-attach) replay cleanly into `__host__.html`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MountedDui {
    pub id: u32,
    pub url: String,
    pub w: u32,
    pub h: u32,
    pub matrix: Option<String>,
}

/// Hard maximum number of concurrently active DUIs tracked by [`NuiManager`].
pub const MAX_ACTIVE_DUIS: usize = 32;

/// A resource's standing `SetNuiFocus` grant, kept so focus can return to it later.
#[derive(Clone, Debug)]
struct FocusClaim {
    resource: String,
    has_focus: bool,
    has_cursor: bool,
    keep_input: bool,
}

/// Manages the WebView2 NUI overlay lifecycle, multi-frame stacking (`MAX_ACTIVE_NUI_FRAMES = 64` unless the server sets `nui_max_frames`),
/// exclusive Focus Lease ownership, outbound `SendNUIMessage` queue, `RegisterNUICallback`
/// dispatch, and RP-locked character/shop UI guards.
pub struct NuiManager {
    surface: OverlaySurface,
    bridge: Option<WebView2Bridge>,
    last_attach_detail: String,
    focus: NuiFocusState,
    focus_owner: Option<String>,
    /// Resources still holding a focus grant, oldest first; the last one is `focus_owner`.
    /// When the owner releases, focus returns to the next one instead of being cleared.
    focus_claims: Vec<FocusClaim>,
    rp_policy: RpUiPolicyState,
    active_url: Option<String>,
    mounted_frames: BTreeMap<String, MountedNuiFrame>,
    /// How many resource frames may be mounted at once (`nui_max_frames`).
    max_frames: usize,
    /// Mounted resource frames hidden under active F07 Streamer Privacy Mode.
    hidden_frames: BTreeSet<String>,
    /// Active DUI iframes tracked across headless/pre-attach and WebView2 re-attach lifecycles.
    mounted_duis: BTreeMap<u32, MountedDui>,
    /// Active DUI IDs hidden under F07 Streamer Privacy Mode.
    hidden_duis: BTreeSet<u32>,
    /// Page sound muted (`set_audio_muted`), sent again to a newly attached backend.
    audio_muted: bool,
    /// Keyed by (owning resource or `None` for host, callback name).
    callbacks: HashMap<(Option<String>, String), NuiCallbackFn>,
    outbound_messages: VecDeque<String>,
    outbound_resource_messages: VecDeque<(String, String)>,
    inbound_queue: VecDeque<NuiCallbackRequest>,
    /// Focus grants are ignored until this instant (set by a user `Shift+Esc`).
    focus_lockout_until: Option<Instant>,
}

impl Default for NuiManager {
    fn default() -> Self {
        Self::new_headless()
    }
}

impl NuiManager {
    /// Creates a headless NUI manager (safe for unit tests and systems without WebView2).
    pub fn new_headless() -> Self {
        Self::with_surface(OverlaySurface::headless(), None)
    }

    /// Creates a NUI manager attached to a game `HWND` (auto-falls back to headless if WebView2 absent).
    pub fn attach_to_hwnd(parent_hwnd: usize) -> Self {
        Self::with_surface(OverlaySurface::attach_to_hwnd(parent_hwnd), None)
    }

    /// Creates a live WebView2 NUI manager backed by a dedicated `americasm-nui-sta` thread,
    /// isolated `<data-mp>\nui-cache\` profile, and BLAKE3-verified [`AssetResolver`].
    ///
    /// Automatically degrades to [`NuiBackendMode::HeadlessFallback`] if WebView2 is absent or
    /// initialization fails — never panics and never blocks the render thread.
    pub fn attach_live_webview2(
        parent_hwnd: usize,
        user_data_folder: PathBuf,
        resolver: AssetResolver,
    ) -> Self {
        let allow_devtools = std::env::var("AMERICASM_NUI_DEVTOOLS")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE"));
        let config = WebView2Config {
            parent_hwnd,
            user_data_folder,
            allow_devtools,
            loader_search_dir: None,
        };
        match WebView2Bridge::spawn(config, resolver) {
            Ok(bridge) => {
                let mut surface = OverlaySurface::attach_to_hwnd(parent_hwnd);
                surface.backend = NuiBackendMode::WebView2DirectComposition;
                let detail = bridge.backend_description().to_owned();
                let mut mgr = Self::with_surface(surface, Some(bridge));
                mgr.last_attach_detail = detail;
                mgr
            }
            Err(reason) => {
                tracing::info!(
                    target: "americasm::nui",
                    reason = %reason,
                    "WebView2 live backend unavailable; using HeadlessFallback"
                );
                let mut mgr = Self::with_surface(OverlaySurface::headless(), None);
                mgr.last_attach_detail = reason;
                mgr
            }
        }
    }

    fn with_surface(surface: OverlaySurface, bridge: Option<WebView2Bridge>) -> Self {
        Self {
            surface,
            bridge,
            last_attach_detail: "headless".to_owned(),
            focus: NuiFocusState::default(),
            focus_owner: None,
            focus_claims: Vec::new(),
            rp_policy: RpUiPolicyState::default(),
            active_url: None,
            mounted_frames: BTreeMap::new(),
            max_frames: MAX_ACTIVE_NUI_FRAMES,
            hidden_frames: BTreeSet::new(),
            mounted_duis: BTreeMap::new(),
            hidden_duis: BTreeSet::new(),
            audio_muted: false,
            callbacks: HashMap::new(),
            outbound_messages: VecDeque::with_capacity(64),
            outbound_resource_messages: VecDeque::with_capacity(64),
            inbound_queue: VecDeque::with_capacity(16),
            focus_lockout_until: None,
        }
    }

    /// Attaches a live WebView2 STA backend to an existing manager (replaying any already-mounted
    /// frames into the freshly created `__host__.html` shell). Falls back cleanly if unavailable.
    pub fn try_attach_live_webview2(
        &mut self,
        parent_hwnd: usize,
        user_data_folder: PathBuf,
        resolver: AssetResolver,
    ) -> bool {
        self.try_attach_live_webview2_with_dir(parent_hwnd, user_data_folder, None, resolver)
    }

    /// Attaches a live WebView2 STA backend, optionally also checking `loader_search_dir` (e.g.
    /// `<asi_dll_dir>`) for `WebView2Loader.dll` before falling back to direct EdgeWebView Runtime.
    pub fn try_attach_live_webview2_with_dir(
        &mut self,
        parent_hwnd: usize,
        user_data_folder: PathBuf,
        loader_search_dir: Option<PathBuf>,
        resolver: AssetResolver,
    ) -> bool {
        if self.bridge.is_some() || parent_hwnd == 0 {
            return self.bridge.is_some();
        }
        let allow_devtools = std::env::var("AMERICASM_NUI_DEVTOOLS")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE"));
        let config = WebView2Config {
            parent_hwnd,
            user_data_folder,
            allow_devtools,
            loader_search_dir,
        };
        match WebView2Bridge::spawn(config, resolver) {
            Ok(bridge) => {
                self.surface.backend = NuiBackendMode::WebView2DirectComposition;
                self.surface.parent_hwnd = parent_hwnd;
                self.last_attach_detail = bridge.backend_description().to_owned();
                for frame in self.mounted_frames() {
                    let is_hidden = self.hidden_frames.contains(&frame.resource);
                    bridge.send(NuiHostCmd::MountFrame {
                        resource: frame.resource.clone(),
                        url: frame.url,
                        layer: frame.layer,
                        z_index: frame.z_index,
                    });
                    if is_hidden {
                        bridge.send(NuiHostCmd::SetFrameHidden {
                            resource: frame.resource,
                            hidden: true,
                        });
                    }
                }
                for dui_cmd in self.replay_dui_cmds() {
                    bridge.send(dui_cmd);
                }
                bridge.send(NuiHostCmd::SetFocus {
                    has_focus: self.focus.has_focus,
                    has_cursor: self.focus.has_cursor,
                    keep_input: self.focus.keep_input,
                    focus_owner: self.focus_owner.clone(),
                });
                if self.surface.width > 0 && self.surface.height > 0 {
                    bridge.send(NuiHostCmd::Resize {
                        width: self.surface.width,
                        height: self.surface.height,
                    });
                }
                if self.audio_muted {
                    bridge.send(NuiHostCmd::SetAudioMuted { muted: true });
                }
                self.bridge = Some(bridge);
                true
            }
            Err(reason) => {
                self.surface.backend = NuiBackendMode::HeadlessFallback;
                self.last_attach_detail = reason;
                false
            }
        }
    }

    /// Stops the live WebView2 backend (before re-attaching with another server's profile).
    /// The STA thread is joined on a helper thread: joining here could block the game thread on
    /// the cross-thread child `HWND` teardown.
    pub fn detach_live_webview2(&mut self) {
        if let Some(bridge) = self.bridge.take() {
            let _ = std::thread::Builder::new()
                .name("americasm-nui-detach".to_owned())
                .spawn(move || drop(bridge));
        }
        self.surface.backend = NuiBackendMode::HeadlessFallback;
    }

    /// Returns the loaded WebView2 backend/version string or the exact fallback failure reason.
    pub fn last_attach_detail(&self) -> &str {
        &self.last_attach_detail
    }

    pub fn backend_mode(&self) -> NuiBackendMode {
        self.surface.backend
    }

    pub fn surface(&self) -> &OverlaySurface {
        &self.surface
    }

    pub fn focus(&self) -> NuiFocusState {
        self.focus
    }

    /// Returns the name of the resource currently holding the NUI focus lease, if any.
    pub fn focus_owner(&self) -> Option<&str> {
        self.focus_owner.as_deref()
    }

    pub fn active_url(&self) -> Option<&str> {
        self.active_url.as_deref()
    }

    pub fn rp_policy(&self) -> &RpUiPolicyState {
        &self.rp_policy
    }

    /// Sets how many resource frames may be mounted at once (the server's `nui_max_frames`),
    /// clamped to [`NUI_FRAME_LIMIT_RANGE`]. Frames already mounted stay. Returns the limit.
    pub fn set_max_frames(&mut self, max: usize) -> usize {
        self.max_frames = max.clamp(*NUI_FRAME_LIMIT_RANGE.start(), *NUI_FRAME_LIMIT_RANGE.end());
        self.max_frames
    }

    /// How many resource frames may be mounted at once.
    pub fn max_frames(&self) -> usize {
        self.max_frames
    }

    /// Mounts or updates a resource `<iframe>` inside `__host__.html` on a deterministic z-layer
    /// (`hud: 100`, `chat: 200`, `modal: 300`, `loading: 900`), enforcing the frame limit
    /// ([`MAX_ACTIVE_NUI_FRAMES`] unless the server set `nui_max_frames`).
    pub fn mount_frame(
        &mut self,
        resource: &str,
        url: &str,
        layer: NuiLayer,
    ) -> Result<MountedNuiFrame, NuiError> {
        let (url_res, _rel) = validate_nui_url(url)?;
        if url_res != resource {
            return Err(NuiError::ResourceMismatch {
                expected: resource.to_owned(),
                actual: url_res,
            });
        }
        if !self.mounted_frames.contains_key(resource)
            && self.mounted_frames.len() >= self.max_frames
        {
            return Err(NuiError::FrameLimitExceeded {
                max: self.max_frames,
            });
        }
        let prev_rev = self
            .mounted_frames
            .get(resource)
            .map_or(0, |f| f.rev.saturating_add(1));
        let frame = MountedNuiFrame {
            resource: resource.to_owned(),
            url: url.to_owned(),
            layer,
            z_index: layer.z_index(),
            rev: prev_rev,
        };
        self.mounted_frames
            .insert(resource.to_owned(), frame.clone());
        self.focus.visible = !self.mounted_frames.is_empty() || self.focus.has_focus;
        if let Some(bridge) = &self.bridge {
            bridge.send(NuiHostCmd::MountFrame {
                resource: frame.resource.clone(),
                url: frame.url.clone(),
                layer: frame.layer,
                z_index: frame.z_index,
            });
            if self.hidden_frames.contains(&frame.resource) {
                bridge.send(NuiHostCmd::SetFrameHidden {
                    resource: frame.resource.clone(),
                    hidden: true,
                });
            }
        }
        Ok(frame)
    }

    /// Mutes or unmutes the sound of every NUI page and DUI (streamer mode: music in a page can
    /// be copyrighted). The game's own sound and voice chat keep playing. Returns `true` if the
    /// state changed.
    pub fn set_audio_muted(&mut self, muted: bool) -> bool {
        if self.audio_muted == muted {
            return false;
        }
        self.audio_muted = muted;
        if let Some(bridge) = &self.bridge {
            bridge.send(NuiHostCmd::SetAudioMuted { muted });
        }
        true
    }

    /// Whether NUI page sound is muted (`set_audio_muted`).
    pub const fn is_audio_muted(&self) -> bool {
        self.audio_muted
    }

    /// Hides or restores a resource's NUI frame (F07 Streamer Privacy Mode).
    ///
    /// Hiding a frame immediately releases any active NUI focus lease owned by that resource so a
    /// hidden frame can never trap keyboard or mouse input. Returns `true` if visibility changed.
    pub fn set_frame_hidden(&mut self, resource: &str, hidden: bool) -> bool {
        let changed = if hidden {
            self.hidden_frames.insert(resource.to_owned())
        } else {
            self.hidden_frames.remove(resource)
        };
        if !changed {
            return false;
        }
        if hidden && self.drop_focus_claim(resource) {
            self.sync_focus_to_backend();
        }
        if let Some(bridge) = &self.bridge {
            bridge.send(NuiHostCmd::SetFrameHidden {
                resource: resource.to_owned(),
                hidden,
            });
        }
        true
    }

    /// Returns `true` if `resource`'s NUI frame is currently hidden by privacy policy.
    pub fn is_frame_hidden(&self, resource: &str) -> bool {
        self.hidden_frames.contains(resource)
    }

    /// Returns the set of resource names whose NUI frames are currently hidden.
    pub fn hidden_frames(&self) -> &BTreeSet<String> {
        &self.hidden_frames
    }

    /// Opens the browser's dev tools window. `false` without a live WebView2 browser.
    pub fn open_dev_tools(&mut self) -> bool {
        match &self.bridge {
            Some(bridge) => {
                bridge.send(NuiHostCmd::OpenDevTools);
                true
            }
            None => false,
        }
    }

    /// Triggers a cache-busted hot-reload of an already-mounted resource frame.
    pub fn reload_frame(&mut self, resource: &str) -> Option<u64> {
        let frame = self.mounted_frames.get_mut(resource)?;
        frame.rev = frame.rev.saturating_add(1);
        let rev = frame.rev;
        if let Some(bridge) = &self.bridge {
            bridge.send(NuiHostCmd::ReloadFrame {
                resource: resource.to_owned(),
                rev,
            });
        }
        Some(rev)
    }

    /// Unmounts a resource's `<iframe>` from `__host__.html`.
    pub fn unmount_frame(&mut self, resource: &str) -> bool {
        self.hidden_frames.remove(resource);
        let removed = self.mounted_frames.remove(resource).is_some();
        if removed && let Some(bridge) = &self.bridge {
            bridge.send(NuiHostCmd::UnmountFrame {
                resource: resource.to_owned(),
            });
        }
        if self.mounted_frames.is_empty() && !self.focus.has_focus {
            self.focus.visible = false;
        }
        removed
    }

    /// Returns all currently mounted frames sorted deterministically by `(z_index, resource)`.
    pub fn mounted_frames(&self) -> Vec<MountedNuiFrame> {
        let mut frames: Vec<MountedNuiFrame> = self.mounted_frames.values().cloned().collect();
        frames.sort_by(|a, b| {
            a.z_index
                .cmp(&b.z_index)
                .then_with(|| a.resource.cmp(&b.resource))
        });
        frames
    }

    /// Returns the number of currently mounted NUI resource frames.
    pub fn mounted_frame_count(&self) -> usize {
        self.mounted_frames.len()
    }

    /// Unregisters a stopping, restarting, or quarantined resource:
    /// - unmounts its `<iframe>`
    /// - removes all NUI callbacks owned by `resource`
    /// - **Focus Lease Auto-Release:** if `focus_owner == Some(resource)`, immediately clears
    ///   focus, cursor, and `keep_input` so a crashing/stopped resource can NEVER trap input!
    ///
    /// Returns `true` if focus was auto-released.
    pub fn unregister_resource(&mut self, resource: &str) -> bool {
        let _ = self.unmount_frame(resource);
        self.callbacks
            .retain(|(owner, _), _| owner.as_deref() != Some(resource));
        self.outbound_resource_messages
            .retain(|(owner, _)| owner != resource);
        // Explicitly cancel and resolve any pending inbound callbacks owned by this resource (U11).
        let mut kept = VecDeque::with_capacity(self.inbound_queue.len());
        while let Some(req) = self.inbound_queue.pop_front() {
            if req.resource == resource {
                if let Some(bridge) = &self.bridge {
                    bridge.send(NuiHostCmd::CallbackReply {
                        resource: req.resource,
                        req_id: req.req_id,
                        ok: false,
                        payload_json: r#"{"error":"resource_stopped"}"#.to_owned(),
                    });
                }
            } else {
                kept.push_back(req);
            }
        }
        self.inbound_queue = kept;
        if self.drop_focus_claim(resource) {
            self.sync_focus_to_backend();
            return true;
        }
        false
    }

    /// Removes `resource`'s focus grant. When it was the focus owner, focus goes back to the most
    /// recent other resource that still holds a grant (its frame visible), or is cleared when
    /// none does. Returns `true` when `resource` was the owner (the focus state changed).
    fn drop_focus_claim(&mut self, resource: &str) -> bool {
        self.focus_claims.retain(|c| c.resource != resource);
        if self.focus_owner.as_deref() != Some(resource) {
            return false;
        }
        let hidden = &self.hidden_frames;
        self.focus_claims.retain(|c| !hidden.contains(&c.resource));
        if let Some(next) = self.focus_claims.last() {
            self.focus_owner = Some(next.resource.clone());
            self.focus.has_focus = next.has_focus;
            self.focus.has_cursor = next.has_cursor;
            self.focus.keep_input = next.keep_input;
            self.focus.visible = true;
        } else {
            self.focus.has_focus = false;
            self.focus.has_cursor = false;
            self.focus.keep_input = false;
            self.focus.visible = !self.mounted_frames.is_empty();
            self.focus_owner = None;
        }
        true
    }

    /// Updates server-authoritative RP policy (character lock & active verified shop zone).
    /// Automatically closes forbidden UI views if the player walks out of a shop or locks their character!
    pub fn set_rp_policy(&mut self, policy: RpUiPolicyState) {
        self.rp_policy = policy;
        match self.focus.active_view {
            ActiveNuiView::CharacterCreator if self.rp_policy.character_locked => {
                self.close_view();
            }
            ActiveNuiView::ClothingShop
                if !matches!(
                    self.rp_policy.active_shop_zone,
                    Some((_, ShopKind::Clothing))
                ) =>
            {
                self.close_view();
            }
            ActiveNuiView::BarberShop
                if !matches!(self.rp_policy.active_shop_zone, Some((_, ShopKind::Barber))) =>
            {
                self.close_view();
            }
            _ => {}
        }
    }

    /// Navigates the NUI overlay to a verified `https://americasm-nui.local/<resource>/<page>` URL.
    pub fn navigate(&mut self, url: &str) -> Result<(), NuiError> {
        let _ = validate_nui_url(url)?;
        self.active_url = Some(url.to_owned());
        Ok(())
    }

    /// Sets AmericasM-compatible NUI focus & cursor routing (`SetNuiFocus(has_focus, has_cursor)`).
    pub fn set_nui_focus(&mut self, has_focus: bool, has_cursor: bool) {
        self.focus.has_focus = has_focus;
        self.focus.has_cursor = has_cursor;
        if has_focus {
            self.focus.visible = true;
        } else if !has_cursor {
            self.focus_owner = None;
            self.focus_claims.clear();
            self.focus.keep_input = false;
        }
        self.sync_focus_to_backend();
    }

    /// Sets NUI focus & cursor routing with explicit **Focus Lease Ownership** attributed to `resource`.
    pub fn set_nui_focus_for(&mut self, resource: &str, has_focus: bool, has_cursor: bool) {
        self.set_nui_focus_for_at(resource, has_focus, has_cursor, Instant::now());
    }

    /// [`Self::set_nui_focus_for`] with an explicit clock. Focus grants are ignored while the
    /// [`EMERGENCY_FOCUS_LOCKOUT`] after a user `Shift+Esc` runs; releases always apply.
    pub fn set_nui_focus_for_at(
        &mut self,
        resource: &str,
        has_focus: bool,
        has_cursor: bool,
        now: Instant,
    ) {
        if (has_focus || has_cursor)
            && (self.focus_lockout_until.is_some_and(|until| now < until)
                || self.hidden_frames.contains(resource))
        {
            return;
        }
        if has_focus || has_cursor {
            // A re-grant keeps the resource's last keep-input choice; a new owner starts with the
            // current one, as before (it usually calls SetNuiFocusKeepInput right after).
            let keep_input = self
                .focus_claims
                .iter()
                .find(|c| c.resource == resource)
                .map_or(self.focus.keep_input, |c| c.keep_input);
            self.focus_claims.retain(|c| c.resource != resource);
            self.focus_claims.push(FocusClaim {
                resource: resource.to_owned(),
                has_focus,
                has_cursor,
                keep_input,
            });
            self.focus_owner = Some(resource.to_owned());
            self.focus.has_focus = has_focus;
            self.focus.has_cursor = has_cursor;
            self.focus.visible = true;
        } else if self.focus_owner.is_none() {
            self.focus_claims.clear();
            self.focus.has_focus = false;
            self.focus.has_cursor = false;
            self.focus.keep_input = false;
            self.focus.visible = !self.mounted_frames.is_empty();
        } else if !self.drop_focus_claim(resource) {
            // Another resource owns focus: only forget this resource's waiting grant.
            return;
        }
        self.sync_focus_to_backend();
    }

    /// Configures `SetNuiFocusKeepInput(keep_input)` so the game can continue receiving movement
    /// controls while a non-blocking NUI panel holds focus.
    pub fn set_nui_focus_keep_input(&mut self, keep_input: bool) {
        self.focus.keep_input = keep_input;
        if let Some(owner) = self.focus_owner.as_deref()
            && let Some(claim) = self.focus_claims.last_mut()
            && claim.resource == owner
        {
            claim.keep_input = keep_input;
        }
        self.sync_focus_to_backend();
    }

    /// Unblockable emergency escape hatch (`Shift+Esc`): immediately clears NUI focus, cursor,
    /// `keep_input`, and focus owner, restoring click-through `WS_EX_TRANSPARENT | WS_EX_NOACTIVATE`.
    pub fn emergency_release_focus(&mut self) {
        self.focus_lockout_until = None;
        self.focus.has_focus = false;
        self.focus.has_cursor = false;
        self.focus.keep_input = false;
        self.focus.active_view = ActiveNuiView::None;
        self.focus.visible = !self.mounted_frames.is_empty();
        self.focus_owner = None;
        self.focus_claims.clear();
        self.sync_focus_to_backend();
    }

    /// User-pressed `Shift+Esc`: [`Self::emergency_release_focus`] plus an
    /// [`EMERGENCY_FOCUS_LOCKOUT`] during which no resource can take focus back.
    pub fn user_emergency_release_focus_at(&mut self, now: Instant) {
        self.emergency_release_focus();
        self.focus_lockout_until = Some(now + EMERGENCY_FOCUS_LOCKOUT);
    }

    /// Forwards game window resize/move dimensions (`WM_SIZE` / `WM_MOVE`) to the compositor surface.
    pub fn resize(&mut self, width: u32, height: u32) {
        self.surface.set_size(width, height);
        if let Some(bridge) = &self.bridge {
            bridge.send(NuiHostCmd::Resize { width, height });
        }
    }

    fn sync_focus_to_backend(&mut self) {
        self.surface
            .apply_focus_state(self.focus.visible, self.focus.has_focus);
        if let Some(bridge) = &self.bridge {
            bridge.send(NuiHostCmd::SetFocus {
                has_focus: self.focus.has_focus,
                has_cursor: self.focus.has_cursor,
                keep_input: self.focus.keep_input,
                focus_owner: self.focus_owner.clone(),
            });
        }
    }

    /// Opens an overlay view while strictly enforcing RP-lock rules!
    ///
    /// - `CharacterCreator` is DENIED once `rp_policy.character_locked == true`.
    /// - `ClothingShop` is DENIED unless inside a server-verified `ShopKind::Clothing` zone.
    /// - `BarberShop` is DENIED unless inside a server-verified `ShopKind::Barber` zone.
    pub fn open_view(&mut self, view: ActiveNuiView) -> Result<(), NuiError> {
        match view {
            ActiveNuiView::CharacterCreator if self.rp_policy.character_locked => {
                return Err(NuiError::RpPolicyDenied(
                    "character is permanently locked; Character Creator cannot reopen".to_owned(),
                ));
            }
            ActiveNuiView::ClothingShop
                if !matches!(
                    self.rp_policy.active_shop_zone,
                    Some((_, ShopKind::Clothing))
                ) =>
            {
                return Err(NuiError::RpPolicyDenied(
                    "must be inside a server-verified Clothing Store zone".to_owned(),
                ));
            }
            ActiveNuiView::BarberShop
                if !matches!(self.rp_policy.active_shop_zone, Some((_, ShopKind::Barber))) =>
            {
                return Err(NuiError::RpPolicyDenied(
                    "must be inside a server-verified Barber Shop zone".to_owned(),
                ));
            }
            _ => {}
        }

        self.focus.active_view = view;
        let (visible, has_focus, has_cursor) = match view {
            ActiveNuiView::None => (false, false, false),
            ActiveNuiView::LoadingScreen | ActiveNuiView::Scoreboard => (true, false, false),
            ActiveNuiView::Chat => (true, true, false),
            ActiveNuiView::ServerBrowser
            | ActiveNuiView::CharacterCreator
            | ActiveNuiView::ClothingShop
            | ActiveNuiView::BarberShop => (true, true, true),
        };
        self.focus.visible = visible;
        self.focus.has_focus = has_focus;
        self.focus.has_cursor = has_cursor;
        self.sync_focus_to_backend();
        Ok(())
    }

    /// Hides the active view and returns 100% of keyboard/mouse input to the game.
    pub fn close_view(&mut self) {
        self.focus = NuiFocusState::default();
        self.focus_owner = None;
        self.focus_claims.clear();
        self.sync_focus_to_backend();
    }

    /// Enqueues an outbound JSON message (`SendNUIMessage`) delivered to the NUI page.
    pub fn send_nui_message(&mut self, json_payload: &str) -> Result<(), NuiError> {
        validate_nui_json_payload(json_payload)?;
        while self.outbound_messages.len() >= MAX_OUTBOUND_QUEUE {
            self.outbound_messages.pop_front();
        }
        self.outbound_messages.push_back(json_payload.to_owned());
        if let Some(bridge) = &self.bridge {
            bridge.send(NuiHostCmd::PostResourceMessage {
                resource: String::new(),
                json: json_payload.to_owned(),
            });
        }
        Ok(())
    }

    /// Builds the ordered replay command sequence needed to recreate all currently active DUIs
    /// (plus their privacy-hidden flag and latest placement matrix) on a freshly attached WebView2
    /// shell.
    pub fn replay_dui_cmds(&self) -> Vec<NuiHostCmd> {
        let mut cmds = Vec::with_capacity(self.mounted_duis.len() * 3);
        for dui in self.mounted_duis.values() {
            cmds.push(NuiHostCmd::MountDui {
                id: dui.id,
                url: dui.url.clone(),
                w: dui.w,
                h: dui.h,
            });
            if self.hidden_duis.contains(&dui.id) {
                cmds.push(NuiHostCmd::SetDuiHidden {
                    id: dui.id,
                    hidden: true,
                });
            }
            if let Some(matrix) = &dui.matrix {
                cmds.push(NuiHostCmd::PlaceDui {
                    id: dui.id,
                    matrix: Some(matrix.clone()),
                });
            }
        }
        cmds
    }

    /// Returns all currently active DUIs sorted deterministically by `id`.
    pub fn mounted_duis(&self) -> Vec<MountedDui> {
        self.mounted_duis.values().cloned().collect()
    }

    /// Hides or reveals DUI `id` under F07 Streamer Privacy Mode. Returns `true` if state changed.
    pub fn set_dui_hidden(&mut self, id: u32, hidden: bool) -> bool {
        let changed = if hidden {
            self.hidden_duis.insert(id)
        } else {
            self.hidden_duis.remove(&id)
        };
        if !changed {
            return false;
        }
        if let Some(bridge) = &self.bridge {
            bridge.send(NuiHostCmd::SetDuiHidden { id, hidden });
        }
        true
    }

    /// Returns `true` if DUI `id` is currently hidden by F07 Streamer Privacy Mode.
    pub fn is_dui_hidden(&self, id: u32) -> bool {
        self.hidden_duis.contains(&id)
    }

    /// Sends a DUI command (`CreateDui` and friends) to the host page, updating tracked DUI state
    /// even while the WebView2 bridge is not yet attached so `try_attach_live_webview2_with_dir`
    /// replays every active DUI cleanly. Returns `true` when the command was valid and accepted.
    pub fn send_dui_cmd(&mut self, cmd: NuiHostCmd) -> bool {
        let valid = match &cmd {
            NuiHostCmd::MountDui { url, .. } | NuiHostCmd::SetDuiUrl { url, .. } => {
                validate_nui_url(url).is_ok()
            }
            NuiHostCmd::PostDuiMessage { json, .. } => validate_nui_json_payload(json).is_ok(),
            NuiHostCmd::UnmountDui { .. }
            | NuiHostCmd::PlaceDui { .. }
            | NuiHostCmd::SetDuiHidden { .. } => true,
            _ => false,
        };
        if !valid {
            return false;
        }
        match &cmd {
            NuiHostCmd::MountDui { id, url, w, h } => {
                if self.mounted_duis.contains_key(id) || self.mounted_duis.len() >= MAX_ACTIVE_DUIS
                {
                    return false;
                }
                self.mounted_duis.insert(
                    *id,
                    MountedDui {
                        id: *id,
                        url: url.clone(),
                        w: *w,
                        h: *h,
                        matrix: None,
                    },
                );
            }
            NuiHostCmd::UnmountDui { id } => {
                self.mounted_duis.remove(id);
                self.hidden_duis.remove(id);
            }
            NuiHostCmd::SetDuiUrl { id, url } => {
                if let Some(dui) = self.mounted_duis.get_mut(id) {
                    dui.url.clone_from(url);
                }
            }
            NuiHostCmd::PlaceDui { id, matrix } => {
                if let Some(dui) = self.mounted_duis.get_mut(id) {
                    dui.matrix.clone_from(matrix);
                }
            }
            NuiHostCmd::SetDuiHidden { id, hidden } => {
                if *hidden {
                    self.hidden_duis.insert(*id);
                } else {
                    self.hidden_duis.remove(id);
                }
            }
            NuiHostCmd::PostDuiMessage { .. } => {}
            _ => return false,
        }
        if let Some(bridge) = &self.bridge {
            bridge.send(cmd);
            return true;
        }
        true
    }

    /// Enqueues an outbound JSON message scoped to `resource`'s mounted `<iframe>`.
    pub fn send_nui_message_to(
        &mut self,
        resource: &str,
        json_payload: &str,
    ) -> Result<(), NuiError> {
        validate_nui_json_payload(json_payload)?;
        while self.outbound_messages.len() >= MAX_OUTBOUND_QUEUE {
            self.outbound_messages.pop_front();
        }
        self.outbound_messages.push_back(json_payload.to_owned());
        while self.outbound_resource_messages.len() >= MAX_OUTBOUND_QUEUE {
            self.outbound_resource_messages.pop_front();
        }
        self.outbound_resource_messages
            .push_back((resource.to_owned(), json_payload.to_owned()));
        if let Some(bridge) = &self.bridge {
            bridge.send(NuiHostCmd::PostResourceMessage {
                resource: resource.to_owned(),
                json: json_payload.to_owned(),
            });
        }
        Ok(())
    }

    /// Drains queued outbound `SendNUIMessage` payloads (for tests or manual pumping).
    pub fn drain_outbound_messages(&mut self) -> Vec<String> {
        self.outbound_messages.drain(..).collect()
    }

    /// Drains queued resource-tagged outbound `(resource, json)` messages.
    pub fn drain_outbound_resource_messages(&mut self) -> Vec<(String, String)> {
        self.outbound_resource_messages.drain(..).collect()
    }

    /// Pushes an inbound callback request (used by headless/unit tests; live WebView2 pushes via `mpsc`).
    pub fn enqueue_inbound_callback(&mut self, req: NuiCallbackRequest) -> Result<(), NuiError> {
        validate_callback_name(&req.callback)?;
        validate_nui_json_payload(&req.payload_json)?;
        if contains_xss_or_unsafe_script(&req.payload_json) {
            return Err(NuiError::InvalidPayload(
                "rejected potential XSS/script injection in NUI callback payload".to_owned(),
            ));
        }
        while self.inbound_queue.len() >= MAX_INBOUND_QUEUE {
            self.inbound_queue.pop_front();
        }
        self.inbound_queue.push_back(req);
        Ok(())
    }

    /// Drains up to `max_count` inbound JS->Rust callback requests (capped to e.g. 8/tick inside
    /// the client Lua watchdog budget so excess traffic backpressures cleanly).
    pub fn drain_inbound_callbacks(&mut self, max_count: usize) -> Vec<NuiCallbackRequest> {
        let mut out = Vec::with_capacity(max_count.min(16));
        while out.len() < max_count {
            let Some(req) = self.inbound_queue.pop_front() else {
                break;
            };
            out.push(req);
        }
        if out.len() < max_count
            && let Some(bridge) = &self.bridge
        {
            let rem = max_count - out.len();
            out.extend(bridge.drain_callbacks(rem));
        }
        out
    }

    /// Sends a JSON callback reply back to `resource`'s iframe for request `req_id`.
    pub fn reply_to_callback(
        &mut self,
        resource: &str,
        req_id: u64,
        ok: bool,
        payload_json: &str,
    ) -> Result<(), NuiError> {
        validate_nui_json_payload(payload_json)?;
        if let Some(bridge) = &self.bridge {
            bridge.send(NuiHostCmd::CallbackReply {
                resource: resource.to_owned(),
                req_id,
                ok,
                payload_json: payload_json.to_owned(),
            });
        }
        Ok(())
    }

    /// Registers a host callback invoked by NUI JavaScript (`RegisterNuiCallback`).
    pub fn register_nui_callback<F>(&mut self, name: &str, handler: F) -> Result<(), NuiError>
    where
        F: Fn(&str) -> Result<String, NuiError> + Send + Sync + 'static,
    {
        validate_callback_name(name)?;
        self.callbacks
            .insert((None, name.to_owned()), Arc::new(handler));
        Ok(())
    }

    /// Registers a resource-owned host callback automatically disposed by [`Self::unregister_resource`].
    pub fn register_resource_callback<F>(
        &mut self,
        resource: &str,
        name: &str,
        handler: F,
    ) -> Result<(), NuiError>
    where
        F: Fn(&str) -> Result<String, NuiError> + Send + Sync + 'static,
    {
        validate_callback_name(name)?;
        // A resource script must never replace a host-owned callback (e.g. `character:create`):
        // it would receive and answer the host UI's privileged requests.
        if self.callbacks.contains_key(&(None, name.to_owned())) {
            return Err(NuiError::RpPolicyDenied(format!(
                "NUI callback '{name}' is reserved by the host"
            )));
        }
        if self
            .callbacks
            .keys()
            .any(|(o, n)| n == name && o.as_deref().is_some_and(|o| o != resource))
        {
            tracing::warn!(
                resource,
                callback = name,
                "NUI callback name already registered by another resource; views dispatch to their own resource's callback first"
            );
        }
        self.callbacks.insert(
            (Some(resource.to_owned()), name.to_owned()),
            Arc::new(handler),
        );
        Ok(())
    }

    /// Validates origin + payload + XSS rules and invokes a registered NUI callback.
    pub fn dispatch_incoming_callback(
        &self,
        origin: &str,
        callback_name: &str,
        payload_json: &str,
    ) -> Result<String, NuiError> {
        self.dispatch_incoming_callback_from(None, origin, callback_name, payload_json)
    }

    /// Like [`Self::dispatch_incoming_callback`], for a view owned by `view_resource`:
    /// that resource's callback wins, then the host/shared entry (FiveM compatibility).
    pub fn dispatch_incoming_callback_from(
        &self,
        view_resource: Option<&str>,
        origin: &str,
        callback_name: &str,
        payload_json: &str,
    ) -> Result<String, NuiError> {
        validate_nui_origin(origin)?;
        validate_callback_name(callback_name)?;
        validate_nui_json_payload(payload_json)?;
        if contains_xss_or_unsafe_script(payload_json) {
            return Err(NuiError::InvalidPayload(
                "rejected potential XSS/script injection in NUI callback payload".to_owned(),
            ));
        }

        // Reject forbidden appearance/character bypass callbacks at the bridge boundary!
        if callback_name == "character:create" && self.rp_policy.character_locked {
            return Err(NuiError::RpPolicyDenied(
                "character is already permanently locked".to_owned(),
            ));
        }
        if callback_name == "shop:applyClothing"
            && !matches!(
                self.rp_policy.active_shop_zone,
                Some((_, ShopKind::Clothing))
            )
        {
            return Err(NuiError::RpPolicyDenied(
                "clothing edits require a server-verified Clothing Store zone".to_owned(),
            ));
        }
        if callback_name == "shop:applyBarber"
            && !matches!(self.rp_policy.active_shop_zone, Some((_, ShopKind::Barber)))
        {
            return Err(NuiError::RpPolicyDenied(
                "barber edits require a server-verified Barber Shop zone".to_owned(),
            ));
        }

        let handler = view_resource
            .and_then(|r| {
                self.callbacks
                    .get(&(Some(r.to_owned()), callback_name.to_owned()))
            })
            .or_else(|| self.callbacks.get(&(None, callback_name.to_owned())))
            // Shared fallback: any resource's callback of that name (lowest owner, deterministic).
            .or_else(|| {
                self.callbacks
                    .iter()
                    .filter(|((_, n), _)| n == callback_name)
                    .min_by(|a, b| a.0.0.cmp(&b.0.0))
                    .map(|(_, h)| h)
            })
            .ok_or_else(|| NuiError::UnknownCallback(callback_name.to_owned()))?;
        let reply = handler(payload_json)?;
        validate_nui_json_payload(&reply)?;
        Ok(reply)
    }
}

#[cfg(test)]
mod dui_lifecycle_and_privacy_tests {
    use super::*;
    use crate::host::{HOST_SHELL_CSS, HOST_SHELL_JS};
    use crate::webview2::encode_host_cmd_json;

    #[test]
    fn p1_6_pre_attach_duis_and_privacy_hidden_state_replay_on_attach() {
        let mut mgr = NuiManager::new_headless();
        assert!(mgr.send_dui_cmd(NuiHostCmd::MountDui {
            id: 1,
            url: "https://americasm-nui.local/cinema/screen.html".to_owned(),
            w: 1280,
            h: 720,
        }));
        assert!(mgr.send_dui_cmd(NuiHostCmd::SetDuiUrl {
            id: 1,
            url: "https://americasm-nui.local/cinema/player.html".to_owned(),
        }));
        let mat = "[1,0,0,0,0,1,0,0,0,0,1,0,0,0,0,1]".to_owned();
        assert!(mgr.send_dui_cmd(NuiHostCmd::PlaceDui {
            id: 1,
            matrix: Some(mat.clone()),
        }));
        assert!(mgr.set_dui_hidden(1, true));
        assert!(mgr.is_dui_hidden(1));
        // Duplicate set_dui_hidden returns false (no redundant command).
        assert!(!mgr.set_dui_hidden(1, true));

        // Second visible DUI without placement matrix yet.
        assert!(mgr.send_dui_cmd(NuiHostCmd::MountDui {
            id: 2,
            url: "https://americasm-nui.local/hud/mini.html".to_owned(),
            w: 320,
            h: 180,
        }));

        let replay = mgr.replay_dui_cmds();
        assert_eq!(
            replay,
            vec![
                NuiHostCmd::MountDui {
                    id: 1,
                    url: "https://americasm-nui.local/cinema/player.html".to_owned(),
                    w: 1280,
                    h: 720,
                },
                NuiHostCmd::SetDuiHidden {
                    id: 1,
                    hidden: true,
                },
                NuiHostCmd::PlaceDui {
                    id: 1,
                    matrix: Some(mat),
                },
                NuiHostCmd::MountDui {
                    id: 2,
                    url: "https://americasm-nui.local/hud/mini.html".to_owned(),
                    w: 320,
                    h: 180,
                },
            ]
        );

        // Unmounting clears both mounted_duis and hidden_duis so it won't replay.
        assert!(mgr.send_dui_cmd(NuiHostCmd::UnmountDui { id: 1 }));
        assert!(!mgr.is_dui_hidden(1));
        assert_eq!(mgr.mounted_duis().len(), 1);
        assert_eq!(mgr.replay_dui_cmds().len(), 1);
    }

    #[test]
    fn p1_6_and_p2_4_host_shell_hides_dui_frames_and_reapplies_transforms_on_resize() {
        assert!(
            HOST_SHELL_CSS.contains(r#".dui-frame[data-privacy-hidden="true"]"#),
            "HOST_SHELL_CSS must hide .dui-frame under F07 Streamer Mode"
        );
        assert!(
            HOST_SHELL_JS.contains(r#"case "__host:setDuiHidden":"#),
            "HOST_SHELL_JS must handle __host:setDuiHidden"
        );
        assert!(
            HOST_SHELL_JS.contains(r#"window.addEventListener("resize""#),
            "HOST_SHELL_JS must re-apply DUI transforms on window resize"
        );
        let json = encode_host_cmd_json(&NuiHostCmd::SetDuiHidden {
            id: 42,
            hidden: true,
        })
        .expect("encoded");
        assert_eq!(
            json,
            r#"{"type":"__host:setDuiHidden","id":42,"hidden":true}"#
        );
    }
}
