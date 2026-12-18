//! Safe Win32 `WndProc` subclass (`SetWindowLongPtrW(GWLP_WNDPROC)`) & clipboard paste for
//! standalone cross-fork `americasm.asi` UI input.
//!
//! - Completely dormant in Singleplayer (`0` hooks installed when `!enabled` or host UI active).
//! - All FFI callbacks wrapped inside [`americasm_hook::ffi_guard`].
//! - Restores original `WndProc` and cursor visibility cleanly on [`uninstall_wndproc_hook`].

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU32, Ordering};
use std::time::Instant;

use crate::command_palette::{ACTION_COMMAND_PALETTE, DEFAULT_PALETTE_VK};
use crate::hud_layout::{ACTION_HUD_EDITOR, DEFAULT_HUD_EDITOR_VK, ViewportMetrics};
use crate::keybinds::{
    ACTION_CHAT, ACTION_CONSOLE, ACTION_SCOREBOARD, ACTION_VOICE_PTT, KeybindRegistry,
};
use crate::notification_center::{ACTION_NOTIFICATION_INBOX, DEFAULT_NOTIFICATION_INBOX_VK};
use crate::overlay_ui::palette::PaletteOverlayInput;
use crate::overlay_ui::{OverlayCommand, OverlayScreen, StandaloneOverlayUi};
use crate::streamer_mode::{ACTION_STREAMER_MODE, DEFAULT_STREAMER_MODE_VK};

/// Maximum characters accepted from a single `Ctrl+V` clipboard paste.
pub const MAX_CLIPBOARD_PASTE_LEN: usize = 256;

/// Win32 message & virtual-key constants shared between live `WndProc` and unit tests.
pub const WM_DESTROY: u32 = 0x0002;
pub const WM_MOVE: u32 = 0x0003;
pub const WM_SIZE: u32 = 0x0005;
pub const WM_KILLFOCUS: u32 = 0x0008;
pub const WM_SETTEXT: u32 = 0x000C;
pub const WM_ENDSESSION: u32 = 0x0016;
pub const WM_SETCURSOR: u32 = 0x0020;
pub const WM_INPUT: u32 = 0x00FF;
pub const WM_KEYDOWN: u32 = 0x0100;
pub const WM_KEYUP: u32 = 0x0101;
pub const WM_CHAR: u32 = 0x0102;
pub const WM_SYSKEYDOWN: u32 = 0x0104;
pub const WM_SYSKEYUP: u32 = 0x0105;
pub const WM_MOUSEMOVE: u32 = 0x0200;
pub const WM_LBUTTONDOWN: u32 = 0x0201;
pub const WM_LBUTTONUP: u32 = 0x0202;
pub const WM_LBUTTONDBLCLK: u32 = 0x0203;
pub const WM_RBUTTONDOWN: u32 = 0x0204;
pub const WM_RBUTTONUP: u32 = 0x0205;
pub const WM_MOUSEWHEEL: u32 = 0x020A;
/// Custom `WM_APP` messages posted from WebView2 `AcceleratorKeyPressed` and render-thread cursor sync.
pub const WM_APP_NUI_F8_TOGGLE: u32 = 0x8041;
pub const WM_APP_NUI_SHIFT_ESC: u32 = 0x8042;
pub const WM_APP_SYNC_CURSOR: u32 = 0x8043;
pub const WM_APP_SYNC_TITLE: u32 = 0x8044;
/// Attach the NUI browser on the window's thread (a server loading page waits for it).
pub const WM_APP_ATTACH_NUI: u32 = 0x8045;
/// A `WM_APP_ATTACH_NUI` is posted and not handled yet.
/// A client script turned the text chat off (`SetTextChatEnabled(false)`): the chat key does
/// not open it. Reset when the session ends.
static SCRIPT_CHAT_DISABLED: AtomicBool = AtomicBool::new(false);

/// `SetTextChatEnabled(enabled)` from a client script.
pub fn set_script_chat_enabled(enabled: bool) {
    SCRIPT_CHAT_DISABLED.store(!enabled, Ordering::Relaxed);
}

/// Whether the chat key may open the chat (no script turned it off).
pub fn script_chat_enabled() -> bool {
    !SCRIPT_CHAT_DISABLED.load(Ordering::Relaxed)
}

static NUI_ATTACH_POSTED: AtomicBool = AtomicBool::new(false);

pub const VK_BACK: u32 = 0x08;
pub const VK_RETURN: u32 = 0x0D;
pub const VK_SHIFT: u32 = 0x10;
pub const VK_CONTROL: u32 = 0x11;
pub const VK_ESCAPE: u32 = 0x1B;
pub const VK_UP: u32 = 0x26;
pub const VK_DOWN: u32 = 0x28;
pub const VK_A: u32 = 0x41;
pub const VK_C: u32 = 0x43;
pub const VK_N: u32 = 0x4E;
pub const VK_T: u32 = 0x54;
pub const VK_V: u32 = 0x56;
pub const VK_Z: u32 = 0x5A;
pub const VK_PGDN: u32 = 0x22;
pub const VK_F1: u32 = 0x70;
pub const VK_F3: u32 = 0x72;
pub const VK_F4: u32 = 0x73;
pub const VK_F8: u32 = 0x77;
pub const VK_F12: u32 = 0x7B;
pub const VK_LSHIFT: u32 = 0xA0;
pub const VK_RSHIFT: u32 = 0xA1;

/// Lock-free active Win32 VK codes synced from [`KeybindRegistry`] (`<data-mp>\keybinds.json`).
static BOUND_VK_CONSOLE: AtomicU32 = AtomicU32::new(VK_F8);
static BOUND_VK_CHAT: AtomicU32 = AtomicU32::new(VK_T);
static BOUND_VK_SCOREBOARD: AtomicU32 = AtomicU32::new(VK_Z);
static BOUND_VK_VOICE_PTT: AtomicU32 = AtomicU32::new(VK_N);
static BOUND_VK_PALETTE: AtomicU32 = AtomicU32::new(DEFAULT_PALETTE_VK);
static BOUND_VK_NOTIFICATION_INBOX: AtomicU32 = AtomicU32::new(DEFAULT_NOTIFICATION_INBOX_VK);
static BOUND_VK_STREAMER_MODE: AtomicU32 = AtomicU32::new(DEFAULT_STREAMER_MODE_VK);
static BOUND_VK_HUD_EDITOR: AtomicU32 = AtomicU32::new(DEFAULT_HUD_EDITOR_VK);

/// Synchronizes lock-free WndProc hotkeys from the persistent [`KeybindRegistry`].
pub fn sync_bound_vks(registry: &KeybindRegistry) {
    BOUND_VK_CONSOLE.store(
        registry.vk_for_action(ACTION_CONSOLE).unwrap_or(VK_F8),
        Ordering::Relaxed,
    );
    BOUND_VK_CHAT.store(
        registry.vk_for_action(ACTION_CHAT).unwrap_or(VK_T),
        Ordering::Relaxed,
    );
    BOUND_VK_SCOREBOARD.store(
        registry.vk_for_action(ACTION_SCOREBOARD).unwrap_or(VK_Z),
        Ordering::Relaxed,
    );
    BOUND_VK_VOICE_PTT.store(
        registry.vk_for_action(ACTION_VOICE_PTT).unwrap_or(VK_N),
        Ordering::Relaxed,
    );
    BOUND_VK_PALETTE.store(
        registry
            .vk_for_action(ACTION_COMMAND_PALETTE)
            .unwrap_or(DEFAULT_PALETTE_VK),
        Ordering::Relaxed,
    );
    BOUND_VK_NOTIFICATION_INBOX.store(
        registry
            .vk_for_action(ACTION_NOTIFICATION_INBOX)
            .unwrap_or(DEFAULT_NOTIFICATION_INBOX_VK),
        Ordering::Relaxed,
    );
    BOUND_VK_STREAMER_MODE.store(
        registry
            .vk_for_action(ACTION_STREAMER_MODE)
            .unwrap_or(DEFAULT_STREAMER_MODE_VK),
        Ordering::Relaxed,
    );
    BOUND_VK_HUD_EDITOR.store(
        registry
            .vk_for_action(ACTION_HUD_EDITOR)
            .unwrap_or(DEFAULT_HUD_EDITOR_VK),
        Ordering::Relaxed,
    );
}

/// Live WebView2 NUI focus & game pause gate consulted by [`process_window_message_with_nui`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct NuiInputGate {
    pub has_focus: bool,
    pub has_cursor: bool,
    pub keep_input: bool,
    pub game_paused: bool,
}

/// Sanitizes pasted clipboard text by stripping ASCII/Unicode control characters (including CR/LF)
/// and bounding length to `max_len` characters.
pub fn sanitize_clipboard_text(raw: &str, max_len: usize) -> String {
    let cap = max_len.min(MAX_CLIPBOARD_PASTE_LEN);
    raw.chars()
        .filter(|c| !c.is_control())
        .take(cap)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Pure, unit-testable keyboard/mouse state tracker for [`process_window_message`].
#[derive(Default)]
pub struct InputTracker {
    pub ctrl_held: bool,
    pub shift_held: bool,
    /// Suppresses the trailing `WM_CHAR('t')` emitted right after pressing `T` to open chat.
    pub skip_next_char: bool,
    pending_high_surrogate: Option<u16>,
    /// Key whose press closed a text input (Enter sends chat, Escape cancels it). Its release
    /// is swallowed too, or the game sees a lone key-up and opens its map or pause menu.
    pub swallow_keyup_vk: Option<u32>,
}

impl InputTracker {
    /// Clears all tracked modifier flags so Alt+Tab or overlay close can never leave stuck keys.
    pub fn reset_modifiers(&mut self) {
        self.ctrl_held = false;
        self.shift_held = false;
        self.skip_next_char = false;
        self.pending_high_surrogate = None;
    }

    // Native WM_CHAR supplies UTF-16 units. The ToUnicode fallback already sends scalars.
    fn decode_char(&mut self, wparam: usize) -> Option<char> {
        let high = self.pending_high_surrogate.take();
        match wparam {
            0xD800..=0xDBFF => {
                self.pending_high_surrogate = Some(wparam as u16);
                None
            }
            0xDC00..=0xDFFF => char::decode_utf16([high?, wparam as u16]).next()?.ok(),
            _ => char::from_u32(u32::try_from(wparam).ok()?),
        }
    }
}

/// Result of dispatching a Win32 window message into the standalone overlay UI.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct InputDispatchResult {
    /// `true` when the overlay consumed the message so it MUST NOT pass through to the host game.
    pub consumed: bool,
    /// Optional high-level command emitted (e.g., Connect, Cancel, SendChat, SetPtt).
    pub command: Option<OverlayCommand>,
}

/// Extracts signed 16-bit `(x, y)` coordinates from a Win32 mouse `LPARAM`.
#[inline]
pub const fn unpack_mouse_lparam(lparam: isize) -> (i32, i32) {
    let x = (lparam & 0xFFFF) as i16 as i32;
    let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
    (x, y)
}

/// Scales Win32 client-area mouse coordinates `(x, y)` from `(client_w, client_h)` into
/// swapchain/overlay canvas pixel coordinates `(canvas_w, canvas_h)`.
///
/// Prevents DPI-scaling and windowed-mode hitbox offsets where the OS client rect dimensions
/// differ from the D3D12 swapchain backbuffer dimensions. Falls back to identity if any
/// dimension is non-positive.
#[inline]
pub fn scale_client_to_canvas(
    x: i32,
    y: i32,
    client_w: i32,
    client_h: i32,
    canvas_w: u32,
    canvas_h: u32,
) -> (f32, f32) {
    if client_w <= 0 || client_h <= 0 || canvas_w == 0 || canvas_h == 0 {
        return (x as f32, y as f32);
    }
    let sx = (x as f32) * (canvas_w as f32) / (client_w as f32);
    let sy = (y as f32) * (canvas_h as f32) / (client_h as f32);
    (sx, sy)
}

/// Extracts signed wheel delta from a Win32 `WM_MOUSEWHEEL` `WPARAM`.
#[inline]
pub const fn unpack_wheel_delta(wparam: usize) -> i32 {
    ((wparam >> 16) & 0xFFFF) as i16 as i32
}

/// Dispatches a Win32 window message against [`StandaloneOverlayUi`] using `clipboard_reader`
/// for `Ctrl+V` paste (1:1 coordinates; see [`process_window_message_scaled`] for DPI/client scaling).
pub fn process_window_message<F>(
    ui: &mut StandaloneOverlayUi,
    tracker: &mut InputTracker,
    msg: u32,
    wparam: usize,
    lparam: isize,
    now: Instant,
    clipboard_reader: F,
) -> InputDispatchResult
where
    F: FnOnce() -> Option<String>,
{
    process_window_message_scaled(
        ui,
        tracker,
        msg,
        wparam,
        lparam,
        None,
        (0, 0),
        now,
        clipboard_reader,
    )
}

/// Dispatches a Win32 window message against [`StandaloneOverlayUi`], scaling mouse `(x, y)`
/// coordinates from `client_size` (`GetClientRect`) to `canvas_size` (swapchain backbuffer)
/// via [`scale_client_to_canvas`] before hit-testing.
#[allow(clippy::too_many_arguments)]
pub fn process_window_message_scaled<F>(
    ui: &mut StandaloneOverlayUi,
    tracker: &mut InputTracker,
    msg: u32,
    wparam: usize,
    lparam: isize,
    client_size: Option<(i32, i32)>,
    canvas_size: (u32, u32),
    now: Instant,
    clipboard_reader: F,
) -> InputDispatchResult
where
    F: FnOnce() -> Option<String>,
{
    process_window_message_with_nui(
        ui,
        tracker,
        NuiInputGate::default(),
        msg,
        wparam,
        lparam,
        client_size,
        canvas_size,
        now,
        clipboard_reader,
    )
}

/// Dispatches a Win32 window message with WebView2 NUI focus gating, `WM_SIZE`/`WM_MOVE`
/// forwarding, and unblockable `F8` (console) + `Shift+Esc` (emergency NUI focus release)
/// escape hatches enforced BEFORE WebView2 focus gating.
#[allow(clippy::too_many_arguments)]
pub fn process_window_message_with_nui<F>(
    ui: &mut StandaloneOverlayUi,
    tracker: &mut InputTracker,
    nui: NuiInputGate,
    msg: u32,
    wparam: usize,
    lparam: isize,
    client_size: Option<(i32, i32)>,
    canvas_size: (u32, u32),
    now: Instant,
    clipboard_reader: F,
) -> InputDispatchResult
where
    F: FnOnce() -> Option<String>,
{
    let map_mouse = |lp: isize| -> (i32, i32) {
        let (raw_x, raw_y) = unpack_mouse_lparam(lp);
        if let Some((cw, ch)) = client_size {
            let (sx, sy) =
                scale_client_to_canvas(raw_x, raw_y, cw, ch, canvas_size.0, canvas_size.1);
            (sx.round() as i32, sy.round() as i32)
        } else {
            (raw_x, raw_y)
        }
    };
    let capturing = ui.captures_input();
    // Never carry half a character across edits, paste, focus loss or reopening chat.
    if tracker.pending_high_surrogate.is_some()
        && (!capturing
            || tracker.ctrl_held
            || !matches!(msg, WM_CHAR | WM_MOUSEMOVE | WM_INPUT | WM_SETCURSOR))
    {
        tracker.pending_high_surrogate = None;
    }
    let nui_mouse_blocks_game = !capturing && nui.has_focus && nui.has_cursor && !nui.keep_input;
    let nui_key_blocks_game = !capturing && nui.has_focus && !nui.keep_input;
    match msg {
        WM_KILLFOCUS => {
            tracker.reset_modifiers();
            ui.scoreboard_open = false;
            InputDispatchResult {
                consumed: false,
                command: Some(OverlayCommand::SetPtt(false)),
            }
        }
        WM_APP_NUI_F8_TOGGLE => {
            ui.toggle_console();
            if !ui.console_open {
                tracker.reset_modifiers();
            }
            InputDispatchResult {
                consumed: true,
                command: None,
            }
        }
        WM_APP_NUI_SHIFT_ESC => {
            tracker.reset_modifiers();
            InputDispatchResult {
                consumed: true,
                command: Some(OverlayCommand::EmergencyReleaseNuiFocus),
            }
        }
        WM_SYSKEYDOWN | WM_SYSKEYUP => {
            let vk = (wparam & 0xFFFF) as u32;
            if msg == WM_SYSKEYUP {
                tracker.reset_modifiers();
            }
            // Never swallow Alt+F4 (window close) or Alt+Enter (fullscreen toggle).
            if matches!(vk, VK_F4 | VK_RETURN) {
                return InputDispatchResult {
                    consumed: false,
                    command: None,
                };
            }
            InputDispatchResult {
                consumed: capturing || nui_key_blocks_game,
                command: None,
            }
        }
        WM_SIZE => {
            let lw = (lparam & 0xFFFF) as u32;
            let lh = ((lparam >> 16) & 0xFFFF) as u32;
            let (width, height) = if lw > 0 && lh > 0 {
                (lw, lh)
            } else if let Some((cw, ch)) = client_size {
                (cw.max(0) as u32, ch.max(0) as u32)
            } else {
                (0, 0)
            };
            InputDispatchResult {
                consumed: false,
                command: Some(OverlayCommand::NuiWindowResized { width, height }),
            }
        }
        WM_MOVE => {
            let (width, height) = client_size
                .map(|(cw, ch)| (cw.max(0) as u32, ch.max(0) as u32))
                .unwrap_or((0, 0));
            InputDispatchResult {
                consumed: false,
                command: Some(OverlayCommand::NuiWindowResized { width, height }),
            }
        }
        WM_MOUSEMOVE => {
            let (x, y) = map_mouse(lparam);
            if ui.palette_state.is_open() && !ui.console_open {
                let _ = ui.handle_palette_input(PaletteOverlayInput::MouseMove { x, y });
                return InputDispatchResult {
                    consumed: true,
                    command: None,
                };
            }
            if ui.hud_editor.is_open() && !ui.console_open {
                let vp = ViewportMetrics::from_physical(
                    canvas_size.0.max(1280),
                    canvas_size.1.max(720),
                );
                let _ = ui
                    .hud_editor
                    .on_mouse_move(x, y, false, &mut ui.hud_layout, vp);
                return InputDispatchResult {
                    consumed: true,
                    command: None,
                };
            }
            ui.on_mouse_move(x, y);
            InputDispatchResult {
                consumed: capturing || nui_mouse_blocks_game,
                command: None,
            }
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            if !capturing {
                return InputDispatchResult {
                    consumed: nui_mouse_blocks_game,
                    command: None,
                };
            }
            let (x, y) = map_mouse(lparam);
            if ui.palette_state.is_open() && !ui.console_open {
                let ev = if msg == WM_LBUTTONDBLCLK {
                    PaletteOverlayInput::MouseDoubleClick { x, y }
                } else {
                    PaletteOverlayInput::MouseClick { x, y }
                };
                let (consumed, command) = ui.handle_palette_input(ev);
                return InputDispatchResult { consumed, command };
            }
            if ui.hud_editor.is_open() && !ui.console_open {
                let vp = ViewportMetrics::from_physical(
                    canvas_size.0.max(1280),
                    canvas_size.1.max(720),
                );
                let _ = ui.hud_editor.on_mouse_down(x, y, &mut ui.hud_layout, vp);
                return InputDispatchResult {
                    consumed: true,
                    command: None,
                };
            }
            let command = ui.on_left_click(x, y, now);
            InputDispatchResult {
                consumed: true,
                command,
            }
        }
        WM_LBUTTONUP => {
            ui.on_left_release();
            if ui.hud_editor.is_open() && !ui.console_open {
                let _ = ui.hud_editor.on_mouse_up(&mut ui.hud_layout);
                return InputDispatchResult {
                    consumed: true,
                    command: None,
                };
            }
            InputDispatchResult {
                consumed: capturing || nui_mouse_blocks_game,
                command: None,
            }
        }
        WM_RBUTTONDOWN | WM_RBUTTONUP => InputDispatchResult {
            consumed: capturing || nui_mouse_blocks_game,
            command: None,
        },
        WM_MOUSEWHEEL => {
            if !capturing {
                return InputDispatchResult {
                    consumed: nui_mouse_blocks_game,
                    command: None,
                };
            }
            let delta = unpack_wheel_delta(wparam);
            if ui.palette_state.is_open() && !ui.console_open {
                let (consumed, command) =
                    ui.handle_palette_input(PaletteOverlayInput::MouseWheel { delta });
                return InputDispatchResult { consumed, command };
            }
            ui.on_mouse_wheel(delta);
            InputDispatchResult {
                consumed: true,
                command: None,
            }
        }
        WM_INPUT => InputDispatchResult {
            consumed: capturing || nui_key_blocks_game || nui_mouse_blocks_game,
            command: None,
        },
        WM_KEYDOWN => {
            tracker.skip_next_char = false;
            let vk = (wparam & 0xFFFF) as u32;
            if matches!(vk, VK_SHIFT | VK_LSHIFT | VK_RSHIFT) {
                tracker.shift_held = true;
                return InputDispatchResult {
                    consumed: capturing || nui_key_blocks_game,
                    command: None,
                };
            }
            // UNBLOCKABLE ESCAPE HATCH #1: F8 ALWAYS fires before WebView2 focus gating.
            // A remapped console key only fires during text entry or focused NUI if it is NOT a
            // printable text-entry key, so binding console to a letter/digit never steals typing.
            let console_vk = BOUND_VK_CONSOLE.load(Ordering::Relaxed);
            let console_shortcut_allowed = vk == VK_F8
                || (vk == console_vk
                    && (!crate::keybinds::is_text_entry_vk(console_vk)
                        || (!capturing && !nui.has_focus)));
            if console_shortcut_allowed {
                let was_open = ui.console_open;
                ui.toggle_console();
                if !ui.console_open {
                    tracker.reset_modifiers();
                } else if !was_open && crate::keybinds::is_text_entry_vk(vk) {
                    tracker.skip_next_char = true;
                }
                return InputDispatchResult {
                    consumed: true,
                    command: None,
                };
            }
            // UNBLOCKABLE ESCAPE HATCH #2: Shift+Esc ALWAYS releases NUI focus before WebView2 gating!
            if tracker.shift_held && vk == VK_ESCAPE {
                tracker.reset_modifiers();
                return InputDispatchResult {
                    consumed: true,
                    command: Some(OverlayCommand::EmergencyReleaseNuiFocus),
                };
            }
            if vk == VK_CONTROL {
                tracker.ctrl_held = true;
                return InputDispatchResult {
                    consumed: capturing || nui_key_blocks_game,
                    command: None,
                };
            }
            // Single-owner F07 Streamer Mode toggle hotkey (default PGDN = 0x22) across all screens.
            let text_input_focused = ui.console_open
                || ui.chat_open
                || ui.palette_state.is_open()
                || ui.direct_connect_focused
                || ui.search_focused
                || ui.creator_open;
            let streamer_vk = BOUND_VK_STREAMER_MODE.load(Ordering::Relaxed);
            if !tracker.ctrl_held
                && !tracker.shift_held
                && ui.on_streamer_mode_key_with_bound(vk, streamer_vk, text_input_focused)
            {
                tracker.swallow_keyup_vk = Some(vk);
                return InputDispatchResult {
                    consumed: true,
                    command: None,
                };
            }
            let notif_vk = BOUND_VK_NOTIFICATION_INBOX.load(Ordering::Relaxed);
            if ui.notification_inbox_ui.open && !ui.console_open {
                if !tracker.ctrl_held && !tracker.shift_held && vk == notif_vk {
                    ui.set_notification_inbox_open(false);
                    tracker.swallow_keyup_vk = Some(vk);
                    return InputDispatchResult {
                        consumed: true,
                        command: None,
                    };
                }
                if ui.on_notification_inbox_key(vk) {
                    if !ui.notification_inbox_ui.open {
                        tracker.swallow_keyup_vk = Some(vk);
                    }
                    return InputDispatchResult {
                        consumed: true,
                        command: None,
                    };
                }
                return InputDispatchResult {
                    consumed: true,
                    command: None,
                };
            }
            let hud_editor_vk = BOUND_VK_HUD_EDITOR.load(Ordering::Relaxed);
            if ui.hud_editor.is_open() && !ui.console_open {
                if !tracker.ctrl_held && !tracker.shift_held && vk == hud_editor_vk {
                    ui.hud_editor.close();
                    tracker.swallow_keyup_vk = Some(vk);
                    return InputDispatchResult {
                        consumed: true,
                        command: None,
                    };
                }
                let vp = ViewportMetrics::from_physical(
                    canvas_size.0.max(1280),
                    canvas_size.1.max(720),
                );
                let _ = ui
                    .hud_editor
                    .on_key_down(vk, tracker.shift_held, &mut ui.hud_layout, vp);
                if !ui.hud_editor.is_open() {
                    tracker.swallow_keyup_vk = Some(vk);
                }
                return InputDispatchResult {
                    consumed: true,
                    command: None,
                };
            }
            let palette_vk = BOUND_VK_PALETTE.load(Ordering::Relaxed);
            if ui.palette_state.is_open() && !ui.console_open {
                if ui.palette_hotkey.matches_toggle_key(
                    vk,
                    tracker.ctrl_held,
                    tracker.shift_held,
                    palette_vk,
                ) {
                    ui.palette_state.close();
                    tracker.swallow_keyup_vk = Some(vk);
                    return InputDispatchResult {
                        consumed: true,
                        command: None,
                    };
                }
                if tracker.ctrl_held && vk == VK_V {
                    if let Some(raw) = clipboard_reader() {
                        let clean = sanitize_clipboard_text(&raw, MAX_CLIPBOARD_PASTE_LEN);
                        let _ = ui.handle_palette_input(PaletteOverlayInput::Paste(clean));
                    }
                    return InputDispatchResult {
                        consumed: true,
                        command: None,
                    };
                }
                let (_, command) = ui.handle_palette_input(PaletteOverlayInput::KeyDown {
                    vk,
                    ctrl: tracker.ctrl_held,
                    shift: tracker.shift_held,
                });
                if !ui.palette_state.is_open() {
                    if vk == VK_ESCAPE {
                        tracker.reset_modifiers();
                    }
                    tracker.swallow_keyup_vk = Some(vk);
                }
                return InputDispatchResult {
                    consumed: true,
                    command,
                };
            }
            if capturing {
                if ui.console_open && vk == VK_UP {
                    ui.console_history_up();
                    return InputDispatchResult {
                        consumed: true,
                        command: None,
                    };
                }
                if ui.console_open && vk == VK_DOWN {
                    ui.console_history_down();
                    return InputDispatchResult {
                        consumed: true,
                        command: None,
                    };
                }
                if tracker.ctrl_held && vk == VK_V {
                    if let Some(raw) = clipboard_reader() {
                        let clean = sanitize_clipboard_text(&raw, MAX_CLIPBOARD_PASTE_LEN);
                        ui.on_paste(&clean);
                    }
                    return InputDispatchResult {
                        consumed: true,
                        command: None,
                    };
                }
                if tracker.ctrl_held && vk == VK_C {
                    ui.on_copy(now);
                    return InputDispatchResult {
                        consumed: true,
                        command: None,
                    };
                }
                if tracker.ctrl_held && vk == VK_A {
                    ui.on_select_all();
                    return InputDispatchResult {
                        consumed: true,
                        command: None,
                    };
                }
                if vk == VK_BACK {
                    ui.on_backspace();
                    return InputDispatchResult {
                        consumed: true,
                        command: None,
                    };
                }
                if vk == VK_RETURN {
                    let command = ui.on_enter();
                    if !ui.captures_input() {
                        tracker.swallow_keyup_vk = Some(VK_RETURN);
                    }
                    return InputDispatchResult {
                        consumed: true,
                        command,
                    };
                }
                if vk == VK_ESCAPE {
                    let command = ui.on_escape();
                    if !ui.captures_input() {
                        tracker.reset_modifiers();
                        tracker.swallow_keyup_vk = Some(VK_ESCAPE);
                    }
                    return InputDispatchResult {
                        consumed: true,
                        command,
                    };
                }
                return InputDispatchResult {
                    consumed: true,
                    command: None,
                };
            }

            if nui.has_focus {
                return InputDispatchResult {
                    consumed: !nui.keep_input,
                    command: None,
                };
            }

            // In-world hotkeys (Browser/Loading/Chat/NUI focus/Pause Menu closed), respecting `<data-mp>\keybinds.json`.
            if ui.screen == OverlayScreen::InWorld && !nui.game_paused {
                if !tracker.ctrl_held
                    && !tracker.shift_held
                    && vk == hud_editor_vk
                    && ui.toggle_hud_editor()
                {
                    tracker.swallow_keyup_vk = Some(vk);
                    return InputDispatchResult {
                        consumed: true,
                        command: None,
                    };
                }
                if !tracker.ctrl_held && !tracker.shift_held && vk == notif_vk {
                    ui.toggle_notification_inbox();
                    tracker.swallow_keyup_vk = Some(vk);
                    return InputDispatchResult {
                        consumed: true,
                        command: None,
                    };
                }
                if ui.palette_hotkey.matches_toggle_key(
                    vk,
                    tracker.ctrl_held,
                    tracker.shift_held,
                    palette_vk,
                ) && ui.toggle_command_palette()
                {
                    tracker.skip_next_char = true;
                    return InputDispatchResult {
                        consumed: true,
                        command: None,
                    };
                }
                let chat_vk = BOUND_VK_CHAT.load(Ordering::Relaxed);
                let scoreboard_vk = BOUND_VK_SCOREBOARD.load(Ordering::Relaxed);
                let ptt_vk = BOUND_VK_VOICE_PTT.load(Ordering::Relaxed);
                if vk == chat_vk && script_chat_enabled() {
                    ui.chat_open = true;
                    ui.chat_input.clear();
                    ui.chat_select_all = false;
                    tracker.skip_next_char = true;
                    return InputDispatchResult {
                        consumed: true,
                        command: None,
                    };
                }
                if vk == scoreboard_vk {
                    ui.scoreboard_open = true;
                    return InputDispatchResult {
                        consumed: false,
                        command: None,
                    };
                }
                if vk == ptt_vk {
                    return InputDispatchResult {
                        consumed: false,
                        command: Some(OverlayCommand::SetPtt(true)),
                    };
                }
                // F8 console binds (`bind keyboard <key> "<command>"`): once per press, not on
                // key repeat. The game still sees the key.
                let is_repeat = (lparam as usize) & (1 << 30) != 0;
                if !is_repeat
                    && !tracker.ctrl_held
                    && !tracker.shift_held
                    && let Some(command) = ui.fire_console_binds(vk)
                {
                    return InputDispatchResult {
                        consumed: false,
                        command,
                    };
                }
            }
            InputDispatchResult::default()
        }
        WM_KEYUP => {
            let vk = (wparam & 0xFFFF) as u32;
            let console_vk = BOUND_VK_CONSOLE.load(Ordering::Relaxed);
            let scoreboard_vk = BOUND_VK_SCOREBOARD.load(Ordering::Relaxed);
            let ptt_vk = BOUND_VK_VOICE_PTT.load(Ordering::Relaxed);
            if matches!(vk, VK_SHIFT | VK_LSHIFT | VK_RSHIFT) {
                tracker.shift_held = false;
            }
            if vk == VK_CONTROL {
                tracker.ctrl_held = false;
            }
            // Always consume F8 / console keyup so closing the console never leaks to the host game,
            // and the release of the Enter/Escape that just closed a text input.
            let closed_input = tracker.swallow_keyup_vk.take_if(|v| *v == vk).is_some();
            let is_console_keyup = vk == VK_F8
                || (vk == console_vk
                    && (!crate::keybinds::is_text_entry_vk(console_vk)
                        || (!capturing && !nui.has_focus)));
            if is_console_keyup || closed_input {
                return InputDispatchResult {
                    consumed: true,
                    command: None,
                };
            }
            // Always release hold-to-view scoreboard and PTT regardless of capturing/NUI focus.
            if vk == scoreboard_vk {
                ui.scoreboard_open = false;
            }
            if vk == ptt_vk {
                return InputDispatchResult {
                    consumed: capturing || nui_key_blocks_game,
                    command: Some(OverlayCommand::SetPtt(false)),
                };
            }
            InputDispatchResult {
                consumed: capturing || nui_key_blocks_game,
                command: None,
            }
        }
        WM_CHAR => {
            if tracker.skip_next_char {
                tracker.skip_next_char = false;
                let opener_vk = if ui.console_open {
                    BOUND_VK_CONSOLE.load(Ordering::Relaxed)
                } else if ui.palette_state.is_open() {
                    BOUND_VK_PALETTE.load(Ordering::Relaxed)
                } else {
                    BOUND_VK_CHAT.load(Ordering::Relaxed)
                };
                if let Some(ch) = char::from_u32(wparam as u32)
                    && (((0x30..=0x5A).contains(&opener_vk)
                        && ch.to_ascii_uppercase() as u32 == opener_vk)
                        || (opener_vk == 0x20 && ch == ' ')
                        || ch == '\u{000B}')
                {
                    return InputDispatchResult {
                        consumed: true,
                        command: None,
                    };
                }
            }
            if !capturing {
                return InputDispatchResult {
                    consumed: nui_key_blocks_game,
                    command: None,
                };
            }
            if !tracker.ctrl_held
                && let Some(ch) = tracker.decode_char(wparam)
                && !ch.is_control()
            {
                if ui.palette_state.is_open() && !ui.console_open {
                    let _ = ui.handle_palette_input(PaletteOverlayInput::TextChar(ch));
                } else {
                    ui.on_text_char(ch);
                }
            }
            InputDispatchResult {
                consumed: true,
                command: None,
            }
        }
        _ => InputDispatchResult::default(),
    }
}

// ---------------------------------------------------------------------------
// Live Win32 WndProc subclass + CF_UNICODETEXT clipboard reader
// ---------------------------------------------------------------------------

static SUBCLASSED_HWND: AtomicIsize = AtomicIsize::new(0);
static ORIGINAL_WNDPROC: AtomicIsize = AtomicIsize::new(0);
static CURSOR_FORCED_VISIBLE: AtomicBool = AtomicBool::new(false);
static CURSOR_SHOW_BALANCE: AtomicI32 = AtomicI32::new(0);

/// Returns `true` if a Win32 `WndProc` subclass is currently installed.
pub fn is_wndproc_hooked() -> bool {
    SUBCLASSED_HWND.load(Ordering::Acquire) != 0 && ORIGINAL_WNDPROC.load(Ordering::Acquire) != 0
}

/// Reads UTF-16 clipboard text safely via `OpenClipboard` / `GetClipboardData(CF_UNICODETEXT)` /
/// `GlobalLock` / `CloseClipboard` (bounded to [`MAX_CLIPBOARD_PASTE_LEN`] UTF-16 units).
#[cfg(all(windows, target_arch = "x86_64"))]
pub fn read_clipboard_text() -> Option<String> {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, OpenClipboard,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalUnlock};

    const CF_UNICODETEXT: u32 = 13;

    // SAFETY: standard Win32 clipboard lock/unlock sequence with guaranteed CloseClipboard.
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let handle = GetClipboardData(CF_UNICODETEXT);
        let result = if handle.is_null() {
            None
        } else {
            let ptr = GlobalLock(handle) as *const u16;
            if ptr.is_null() {
                None
            } else {
                let mut len = 0usize;
                while len < MAX_CLIPBOARD_PASTE_LEN && *ptr.add(len) != 0 {
                    len += 1;
                }
                let slice = std::slice::from_raw_parts(ptr, len);
                let text = String::from_utf16_lossy(slice);
                let _ = GlobalUnlock(handle);
                Some(sanitize_clipboard_text(&text, MAX_CLIPBOARD_PASTE_LEN))
            }
        };
        let _ = CloseClipboard();
        result
    }
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
pub fn read_clipboard_text() -> Option<String> {
    None
}

/// Copies UTF-16 text into the Windows clipboard (`CF_UNICODETEXT`), returning `true` on success.
#[cfg(all(windows, target_arch = "x86_64"))]
pub fn write_clipboard_text(text: &str) -> bool {
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock,
    };

    const CF_UNICODETEXT: u32 = 13;

    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes_len = wide.len().saturating_mul(std::mem::size_of::<u16>());
    // SAFETY: standard Win32 clipboard ownership transfer via GlobalAlloc(GMEM_MOVEABLE).
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return false;
        }
        let _ = EmptyClipboard();
        let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes_len);
        if hmem.is_null() {
            let _ = CloseClipboard();
            return false;
        }
        let dst = GlobalLock(hmem) as *mut u16;
        if dst.is_null() {
            let _ = GlobalFree(hmem);
            let _ = CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
        let _ = GlobalUnlock(hmem);
        let ok = !SetClipboardData(CF_UNICODETEXT, hmem).is_null();
        if !ok {
            let _ = GlobalFree(hmem);
        }
        let _ = CloseClipboard();
        ok
    }
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
pub fn write_clipboard_text(_text: &str) -> bool {
    false
}

static DESIRED_CURSOR_VISIBLE: AtomicBool = AtomicBool::new(false);
static DESIRED_WINDOW_TITLE: std::sync::OnceLock<std::sync::Mutex<String>> =
    std::sync::OnceLock::new();

/// Formats the branded MP window title (`"AmericasM"` or `"AmericasM - <server>"`),
/// replacing `larp.exe`'s `"Americas | LarpCity..."` titlebar in MP mode.
pub fn format_americasm_window_title(server_name: Option<&str>) -> String {
    let clean = server_name
        .map(|s| {
            s.chars()
                .filter(|c| !c.is_control())
                .take(80)
                .collect::<String>()
        })
        .unwrap_or_default();
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        "AmericasM".to_owned()
    } else {
        format!("AmericasM - {trimmed}")
    }
}

/// Updates the hooked game window titlebar and taskbar caption to `"AmericasM"` or
/// `"AmericasM - <server_name>"` asynchronously on the HWND UI thread (100% SP-dormant).
pub fn set_window_title_brand(server_name: Option<&str>) {
    let title = format_americasm_window_title(server_name);
    let cell = DESIRED_WINDOW_TITLE.get_or_init(|| std::sync::Mutex::new("AmericasM".to_owned()));
    if let Ok(mut guard) = cell.lock() {
        if *guard == title {
            return;
        }
        *guard = title.clone();
    }
    crate::diag_log::log("window_title", &format!("title='{title}'"));
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;
        let hwnd = SUBCLASSED_HWND.load(Ordering::Acquire);
        if hwnd != 0 {
            // SAFETY: posting custom `WM_APP_SYNC_TITLE` asynchronously to subclassed HWND.
            unsafe {
                let _ = PostMessageW(hwnd as *mut core::ffi::c_void, WM_APP_SYNC_TITLE, 0, 0);
            }
        }
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn current_branded_title_utf16() -> Vec<u16> {
    let title = DESIRED_WINDOW_TITLE
        .get()
        .and_then(|m| m.try_lock().ok().map(|g| g.clone()))
        .unwrap_or_else(|| "AmericasM".to_owned());
    title.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn force_unclip_and_show_arrow_cursor() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CURSORINFO, GetCursorInfo, IDC_ARROW, LoadCursorW, SetCursor, ShowCursor,
    };
    // SAFETY: standard Win32 cursor visibility + unclip calls on the HWND UI thread.
    unsafe {
        let _ = ClipCursor(core::ptr::null());
        let mut ci: CURSORINFO = core::mem::zeroed();
        ci.cbSize = core::mem::size_of::<CURSORINFO>() as u32;
        if GetCursorInfo(&mut ci) != 0 && (ci.flags & 1) == 0 {
            let mut added = 0i32;
            let mut count = ShowCursor(1);
            added += 1;
            while count < 0 && added < 16 {
                count = ShowCursor(1);
                added += 1;
            }
            CURSOR_SHOW_BALANCE.fetch_add(added, Ordering::AcqRel);
        }
        let arrow = LoadCursorW(core::ptr::null_mut(), IDC_ARROW);
        if !arrow.is_null() {
            let _ = SetCursor(arrow);
        }
    }
}

/// Applies `ShowCursor` + `ClipCursor(NULL)` strictly on the subclassed HWND's UI thread so
/// Win32 per-thread cursor display counters never desync with the D3D12 `Present()` render thread.
#[cfg(all(windows, target_arch = "x86_64"))]
fn apply_cursor_visibility_on_ui_thread(want_visible: bool) {
    use windows_sys::Win32::UI::WindowsAndMessaging::ShowCursor;
    let prev = CURSOR_FORCED_VISIBLE.swap(want_visible, Ordering::AcqRel);
    if want_visible {
        // Always unclip and ensure visible even if `prev == true` (host game may have re-hidden/clipped).
        force_unclip_and_show_arrow_cursor();
        return;
    }
    if prev == want_visible {
        return;
    }
    // SAFETY: balanced Win32 ShowCursor call on the HWND UI thread.
    unsafe {
        let balance = CURSOR_SHOW_BALANCE.swap(0, Ordering::AcqRel);
        let to_hide = balance.max(1);
        for _ in 0..to_hide {
            let _ = ShowCursor(0);
        }
    }
}

/// Requests cursor visibility changes from any thread (e.g., D3D12 `Present()`).
/// Dispatches `WM_APP_SYNC_CURSOR` to the subclassed HWND UI thread instead of calling
/// `ShowCursor` directly from the render thread.
#[cfg(all(windows, target_arch = "x86_64"))]
pub fn sync_cursor_visibility(want_visible: bool) {
    use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;
    let prev = DESIRED_CURSOR_VISIBLE.swap(want_visible, Ordering::AcqRel);
    if prev == want_visible {
        return;
    }
    crate::diag_log::log("cursor_sync", &format!("want_visible={want_visible}"));
    let hwnd = SUBCLASSED_HWND.load(Ordering::Acquire);
    if hwnd != 0 {
        // SAFETY: posting a custom `WM_APP` message to the live subclassed window handle.
        unsafe {
            let _ = PostMessageW(
                hwnd as *mut core::ffi::c_void,
                WM_APP_SYNC_CURSOR,
                usize::from(want_visible),
                0,
            );
        }
    }
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
pub fn sync_cursor_visibility(_want_visible: bool) {}

/// Asks the game window's thread to attach the NUI browser, from any thread. The browser needs
/// a thread with a message loop, and while the world loads the script tick (which attaches it
/// otherwise) does not run. One request is in flight at a time.
#[cfg(all(windows, target_arch = "x86_64"))]
pub fn request_nui_attach_on_ui_thread() {
    use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;
    let hwnd = SUBCLASSED_HWND.load(Ordering::Acquire);
    if hwnd == 0 || NUI_ATTACH_POSTED.swap(true, Ordering::AcqRel) {
        return;
    }
    // SAFETY: posting a custom `WM_APP` message to the live subclassed window handle.
    let posted = unsafe {
        PostMessageW(hwnd as *mut core::ffi::c_void, WM_APP_ATTACH_NUI, 0, 0)
    };
    if posted == 0 {
        NUI_ATTACH_POSTED.store(false, Ordering::Release);
    }
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
pub fn request_nui_attach_on_ui_thread() {}

/// The client area size of `hwnd` in pixels, if it has one.
#[cfg(all(windows, target_arch = "x86_64"))]
pub fn client_size(hwnd: usize) -> Option<(u32, u32)> {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect;
    if hwnd == 0 {
        return None;
    }
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: `GetClientRect` on a window handle the overlay captured, into a local `RECT`.
    if unsafe { GetClientRect(hwnd as *mut core::ffi::c_void, &mut rc) } == 0 {
        return None;
    }
    let w = u32::try_from(rc.right - rc.left).ok()?;
    let h = u32::try_from(rc.bottom - rc.top).ok()?;
    (w > 0 && h > 0).then_some((w, h))
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
pub fn client_size(_hwnd: usize) -> Option<(u32, u32)> {
    None
}

/// Installs a panic-safe `SetWindowLongPtrW(GWLP_WNDPROC)` subclass on `hwnd` if not yet hooked.
///
/// # Safety
/// `hwnd` must be a valid top-level window handle belonging to the current process.
#[cfg(all(windows, target_arch = "x86_64"))]
pub unsafe fn ensure_wndproc_hooked(hwnd: isize) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GWLP_WNDPROC, SetWindowLongPtrW};

    if hwnd == 0 || crate::runtime::is_detaching() || crate::host_abi::is_host_ui_active() {
        return false;
    }
    let cur = SUBCLASSED_HWND.load(Ordering::Acquire);
    if cur == hwnd {
        return true;
    }
    if cur != 0 {
        uninstall_wndproc_hook();
    }
    // SAFETY: subclassing the active swapchain's process window with `overlay_wndproc`.
    let prev = unsafe {
        SetWindowLongPtrW(
            hwnd as *mut core::ffi::c_void,
            GWLP_WNDPROC,
            overlay_wndproc as *const () as usize as isize,
        )
    };
    if prev == 0 {
        crate::diag_log::log("wndproc", &format!("hooked=false hwnd=0x{hwnd:x}"));
        return false;
    }
    ORIGINAL_WNDPROC.store(prev, Ordering::Release);
    SUBCLASSED_HWND.store(hwnd, Ordering::Release);
    apply_americasm_window_icon(hwnd as *mut core::ffi::c_void);
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;
        // SAFETY: asynchronously apply initial `"AmericasM"` branded title on HWND UI thread.
        unsafe {
            let _ = PostMessageW(hwnd as *mut core::ffi::c_void, WM_APP_SYNC_TITLE, 0, 0);
        }
    }
    crate::diag_log::log("wndproc", &format!("hooked=true hwnd=0x{hwnd:x}"));
    true
}

/// Embedded official A1 multi-size `.ico` (16..256px PNG-compressed frames) applied to the
/// hooked game HWND in MP mode so the Windows taskbar & titlebar show the crisp AmericasM logo.
#[cfg(all(windows, target_arch = "x86_64"))]
const AMERICASM_GAME_ICO: &[u8] =
    include_bytes!("../../../apps/americasm-installer/assets/americasm.ico");

#[cfg(all(windows, target_arch = "x86_64"))]
fn extract_ico_frame(ico: &[u8], target_size: u32) -> Option<&[u8]> {
    if ico.len() < 6 {
        return None;
    }
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    let mut best: Option<(u32, &[u8])> = None;
    for i in 0..count {
        let off = 6 + i * 16;
        if off + 16 > ico.len() {
            break;
        }
        let w = if ico[off] == 0 { 256 } else { ico[off] as u32 };
        let size =
            u32::from_le_bytes([ico[off + 8], ico[off + 9], ico[off + 10], ico[off + 11]]) as usize;
        let data_off =
            u32::from_le_bytes([ico[off + 12], ico[off + 13], ico[off + 14], ico[off + 15]])
                as usize;
        if data_off.saturating_add(size) > ico.len() || size == 0 {
            continue;
        }
        let diff = w.abs_diff(target_size);
        if best.is_none_or(|(bd, _)| diff < bd) {
            best = Some((diff, &ico[data_off..data_off + size]));
        }
    }
    best.map(|(_, bytes)| bytes)
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn apply_americasm_window_icon(hwnd: *mut core::ffi::c_void) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateIconFromResourceEx, PostMessageW, WM_SETICON,
    };
    const ICON_SMALL: usize = 0;
    const ICON_BIG: usize = 1;
    // SAFETY: valid PNG icon frames from embedded ICO, posted asynchronously via PostMessageW
    // so we never deadlock cross-thread WndProc.
    unsafe {
        if let Some(big_bytes) = extract_ico_frame(AMERICASM_GAME_ICO, 48) {
            let hbig = CreateIconFromResourceEx(
                big_bytes.as_ptr(),
                big_bytes.len() as u32,
                1,
                0x0003_0000,
                48,
                48,
                0,
            );
            if !hbig.is_null() {
                let _ = PostMessageW(hwnd, WM_SETICON, ICON_BIG, hbig as isize);
            }
        }
        if let Some(small_bytes) = extract_ico_frame(AMERICASM_GAME_ICO, 16) {
            let hsmall = CreateIconFromResourceEx(
                small_bytes.as_ptr(),
                small_bytes.len() as u32,
                1,
                0x0003_0000,
                16,
                16,
                0,
            );
            if !hsmall.is_null() {
                let _ = PostMessageW(hwnd, WM_SETICON, ICON_SMALL, hsmall as isize);
            }
        }
    }
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
pub unsafe fn ensure_wndproc_hooked(_hwnd: isize) -> bool {
    false
}

/// Restores the original `WndProc` and cursor state cleanly on detach/shutdown.
pub fn uninstall_wndproc_hook() {
    sync_cursor_visibility(false);
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GWLP_WNDPROC, SetWindowLongPtrW};

        let hwnd = SUBCLASSED_HWND.swap(0, Ordering::AcqRel);
        let orig = ORIGINAL_WNDPROC.swap(0, Ordering::AcqRel);
        if hwnd != 0 && orig != 0 {
            // SAFETY: restoring the exact `WndProc` previously returned by `SetWindowLongPtrW`.
            unsafe {
                let _ = SetWindowLongPtrW(hwnd as *mut core::ffi::c_void, GWLP_WNDPROC, orig);
            }
        }
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
#[link(name = "user32")]
unsafe extern "system" {
    fn ClipCursor(lp_rect: *const core::ffi::c_void) -> i32;
    fn GetFocus() -> *mut core::ffi::c_void;
    fn SetFocus(hwnd: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
    fn GetKeyboardState(lp_key_state: *mut u8) -> i32;
    fn ToUnicode(
        w_virt_key: u32,
        w_scan_code: u32,
        lp_key_state: *const u8,
        pwsz_buff: *mut u16,
        cch_buff: i32,
        w_flags: u32,
    ) -> i32;
}

/// Translates a `WM_KEYDOWN` directly to Unicode characters when the host game's Win32 message
/// loop does not call `TranslateMessage` (so no `WM_CHAR` is queued after `WM_KEYDOWN`).
#[cfg(all(windows, target_arch = "x86_64"))]
unsafe fn synthesize_wm_char_if_untranslated(
    hwnd: *mut core::ffi::c_void,
    wparam: usize,
    lparam: isize,
    client_size: Option<(i32, i32)>,
) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MSG, PM_NOREMOVE, PeekMessageW};

    let vk = (wparam & 0xFFFF) as u32;
    if matches!(
        vk,
        VK_BACK
            | VK_RETURN
            | VK_ESCAPE
            | VK_SHIFT
            | VK_LSHIFT
            | VK_RSHIFT
            | VK_CONTROL
            | VK_UP
            | VK_DOWN
            | VK_F4
            | VK_F8
    ) {
        return;
    }

    // If `TranslateMessage` already ran in the host pump, `WM_CHAR` is already queued right now;
    // do not synthesize a duplicate character.
    let mut queued = MSG {
        hwnd: core::ptr::null_mut(),
        message: 0,
        wParam: 0,
        lParam: 0,
        time: 0,
        pt: windows_sys::Win32::Foundation::POINT { x: 0, y: 0 },
    };
    // SAFETY: valid stack `MSG` struct and live `hwnd`.
    if unsafe { PeekMessageW(&mut queued, hwnd, WM_CHAR, WM_CHAR, PM_NOREMOVE) } != 0 {
        return;
    }

    let mut kb = [0u8; 256];
    // SAFETY: 256-byte Win32 keyboard state buffer.
    if unsafe { GetKeyboardState(kb.as_mut_ptr()) } == 0 {
        return;
    }
    if (kb[VK_CONTROL as usize] & 0x80) != 0 {
        return;
    }
    let scan_code = ((lparam >> 16) & 0xFF) as u32;
    let mut buf = [0u16; 8];
    // SAFETY: valid keyboard state + output buffer (`w_flags = 4` preserves dead-key state on Win10+).
    let count = unsafe {
        ToUnicode(
            vk,
            scan_code,
            kb.as_ptr(),
            buf.as_mut_ptr(),
            buf.len() as i32,
            4,
        )
    };
    if count > 0 {
        let len = (count as usize).min(buf.len());
        for ch in char::decode_utf16(buf[..len].iter().copied()).flatten() {
            if !ch.is_control() {
                let _ = crate::overlay_d3d12::handle_live_wndproc_message(
                    WM_CHAR,
                    ch as usize,
                    lparam,
                    client_size,
                );
            }
        }
    }
}

/// The game window is going away (closed, or Windows is logging off or shutting down).
pub fn is_game_closing(msg: u32, wparam: usize) -> bool {
    msg == WM_DESTROY || (msg == WM_ENDSESSION && wparam != 0)
}

#[cfg(all(windows, target_arch = "x86_64"))]
unsafe extern "system" fn overlay_wndproc(
    hwnd: *mut core::ffi::c_void,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{CallWindowProcW, GetClientRect};

    if msg == WM_APP_SYNC_CURSOR {
        apply_cursor_visibility_on_ui_thread(DESIRED_CURSOR_VISIBLE.load(Ordering::Acquire));
        return 0;
    }
    if msg == WM_APP_ATTACH_NUI {
        NUI_ATTACH_POSTED.store(false, Ordering::Release);
        crate::runtime::attach_nui_on_ui_thread();
        return 0;
    }
    if is_game_closing(msg, wparam) {
        crate::runtime::leave_on_window_close();
    }
    if msg == WM_APP_SYNC_TITLE {
        let orig = ORIGINAL_WNDPROC.load(Ordering::Acquire);
        if orig != 0 {
            let wide = current_branded_title_utf16();
            // SAFETY: forwarding `WM_SETTEXT` with null-terminated UTF-16 branded title to original WndProc.
            let proc_fn: unsafe extern "system" fn(
                *mut core::ffi::c_void,
                u32,
                usize,
                isize,
            ) -> isize = unsafe { std::mem::transmute(orig as usize) };
            return unsafe {
                CallWindowProcW(Some(proc_fn), hwnd, WM_SETTEXT, 0, wide.as_ptr() as isize)
            };
        }
        return 0;
    }
    if msg == WM_SETTEXT && crate::overlay_d3d12::is_overlay_active() {
        let orig = ORIGINAL_WNDPROC.load(Ordering::Acquire);
        if orig != 0 {
            let wide = current_branded_title_utf16();
            // SAFETY: intercept host emulator's `"Americas | LarpCity..."` title updates and
            // substitute `"AmericasM"` / `"AmericasM - <server>"` in MP mode.
            let proc_fn: unsafe extern "system" fn(
                *mut core::ffi::c_void,
                u32,
                usize,
                isize,
            ) -> isize = unsafe { std::mem::transmute(orig as usize) };
            return unsafe {
                CallWindowProcW(Some(proc_fn), hwnd, WM_SETTEXT, 0, wide.as_ptr() as isize)
            };
        }
    }
    if msg == WM_SETCURSOR && DESIRED_CURSOR_VISIBLE.load(Ordering::Acquire) {
        let hit_test = (lparam & 0xFFFF) as u16;
        if hit_test == 1 {
            // HTCLIENT: ensure the standard arrow cursor stays visible and unclipped while overlay/NUI wants it.
            force_unclip_and_show_arrow_cursor();
            return 1;
        }
    }
    if msg == WM_MOUSEMOVE && DESIRED_CURSOR_VISIBLE.load(Ordering::Acquire) {
        force_unclip_and_show_arrow_cursor();
    }
    match msg {
        // The pause map zooms with the wheel (read at the next pad reading).
        WM_MOUSEWHEEL => crate::pad_input::on_wheel(unpack_wheel_delta(wparam)),
        // Presses kept for the next pad reading, so a click shorter than its interval counts.
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => crate::pad_input::on_button_down(0),
        // 0x0206 WM_RBUTTONDBLCLK; 0x0207 / 0x0209 WM_MBUTTONDOWN / WM_MBUTTONDBLCLK.
        WM_RBUTTONDOWN | 0x0206 => crate::pad_input::on_button_down(1),
        0x0207 | 0x0209 => crate::pad_input::on_button_down(2),
        _ => {}
    }

    let orig = ORIGINAL_WNDPROC.load(Ordering::Acquire);
    // Hold-to-run taps go straight to the game: they must not type into chat or count as real.
    let injected_sprint_tap = matches!(msg, WM_KEYDOWN | WM_KEYUP)
        && crate::sprint_assist::is_injected(unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::GetMessageExtraInfo()
        } as usize);
    if !injected_sprint_tap {
        match msg {
            WM_KEYDOWN => crate::sprint_assist::on_real_key_message(true, wparam),
            WM_KEYUP => crate::sprint_assist::on_real_key_message(false, wparam),
            WM_KILLFOCUS => crate::sprint_assist::on_focus_lost(),
            _ => {}
        }
    }
    let consumed = !injected_sprint_tap
        && americasm_hook::ffi_guard("asi::overlay_wndproc", false, || {
            let mut rc = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            // SAFETY: `hwnd` is the live subclassed window handle passed by Windows.
            let client_size = if !hwnd.is_null() && unsafe { GetClientRect(hwnd, &mut rc) } != 0 {
                let cw = rc.right - rc.left;
                let ch = rc.bottom - rc.top;
                (cw > 0 && ch > 0).then_some((cw, ch))
            } else {
                None
            };
            let was_capturing = crate::overlay_d3d12::is_overlay_capturing_input();
            let handled =
                crate::overlay_d3d12::handle_live_wndproc_message(msg, wparam, lparam, client_size);
            if handled && !hwnd.is_null() {
                if matches!(msg, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK) && unsafe { GetFocus() } != hwnd
                {
                    unsafe {
                        let _ = SetFocus(hwnd);
                    }
                } else if msg == WM_KEYDOWN && was_capturing {
                    unsafe {
                        synthesize_wm_char_if_untranslated(hwnd, wparam, lparam, client_size);
                    }
                }
            }
            handled
        });
    if consumed {
        return 0;
    }
    if msg == WM_MOUSEWHEEL {
        crate::script_controls::on_wheel(unpack_wheel_delta(wparam));
    }
    if orig != 0 {
        // SAFETY: forwarding unhandled message to the original window procedure.
        let proc_fn: unsafe extern "system" fn(*mut core::ffi::c_void, u32, usize, isize) -> isize =
            unsafe { std::mem::transmute(orig as usize) };
        unsafe { CallWindowProcW(Some(proc_fn), hwnd, msg, wparam, lparam) }
    } else {
        0
    }
}

#[cfg(test)]
mod qa_fix_tests {
    use super::*;
    use crate::overlay_ui::{HitAction, InWorldHudSnapshot, OverlayCanvas};

    #[test]
    fn the_server_is_told_only_when_the_window_really_goes_away() {
        assert!(is_game_closing(WM_DESTROY, 0));
        assert!(is_game_closing(WM_ENDSESSION, 1));
        // Logoff cancelled, or a window that is only losing focus or moving: stay connected.
        assert!(!is_game_closing(WM_ENDSESSION, 0));
        assert!(!is_game_closing(WM_KILLFOCUS, 0));
        assert!(!is_game_closing(WM_MOVE, 0));
    }

    #[test]
    fn alt_f4_and_alt_enter_never_swallowed_and_quit_button_emits_quit() {
        let mut ui = StandaloneOverlayUi::new("https://americasm.tech");
        assert_eq!(ui.screen, OverlayScreen::StartupBrowser);
        let mut tracker = InputTracker::default();
        let now = Instant::now();

        // Alt+F4 and Alt+Enter must NOT be consumed even on StartupBrowser.
        let r_f4 = process_window_message_with_nui(
            &mut ui,
            &mut tracker,
            NuiInputGate::default(),
            WM_SYSKEYDOWN,
            VK_F4 as usize,
            0,
            Some((1280, 720)),
            (1280, 720),
            now,
            || None,
        );
        assert!(!r_f4.consumed, "Alt+F4 must never be swallowed");

        let r_enter = process_window_message_with_nui(
            &mut ui,
            &mut tracker,
            NuiInputGate::default(),
            WM_SYSKEYDOWN,
            VK_RETURN as usize,
            0,
            Some((1280, 720)),
            (1280, 720),
            now,
            || None,
        );
        assert!(!r_enter.consumed, "Alt+Enter must never be swallowed");

        // Render Startup Browser and verify Exit button (HitAction::ClickQuit) emits OverlayCommand::Quit.
        let mut canvas = OverlayCanvas::new(1280, 720);
        ui.render(&mut canvas, &InWorldHudSnapshot::default());
        let quit_rect = ui
            .hit_rects
            .iter()
            .find_map(|(rect, act)| (*act == HitAction::ClickQuit).then_some(*rect))
            .expect("Startup Browser must render Exit button (HitAction::ClickQuit)");
        let cx = quit_rect.x + quit_rect.w / 2;
        let cy = quit_rect.y + quit_rect.h / 2;
        assert_eq!(ui.on_left_click(cx, cy, now), Some(OverlayCommand::Quit));
    }

    #[test]
    fn keyup_releases_scoreboard_ptt_f8_and_killfocus_and_pause_gate() {
        let mut ui = StandaloneOverlayUi::new("https://americasm.tech");
        ui.screen = OverlayScreen::InWorld;
        let mut tracker = InputTracker::default();
        let now = Instant::now();

        // 1. Pause menu gates T / Z / N.
        let paused = NuiInputGate {
            game_paused: true,
            ..NuiInputGate::default()
        };
        let r_t = process_window_message_with_nui(
            &mut ui,
            &mut tracker,
            paused,
            WM_KEYDOWN,
            VK_T as usize,
            0,
            None,
            (1280, 720),
            now,
            || None,
        );
        assert!(
            !r_t.consumed && !ui.chat_open,
            "T must not open chat when game is paused"
        );

        // 2. Open scoreboard (Z) and press N, then open F8 console (capturing = true).
        let _ = process_window_message_with_nui(
            &mut ui,
            &mut tracker,
            NuiInputGate::default(),
            WM_KEYDOWN,
            VK_Z as usize,
            0,
            None,
            (1280, 720),
            now,
            || None,
        );
        assert!(ui.scoreboard_open);
        ui.console_open = true;

        // WM_KEYUP for Z and N must STILL clear scoreboard and emit SetPtt(false) while capturing!
        let _ = process_window_message_with_nui(
            &mut ui,
            &mut tracker,
            NuiInputGate::default(),
            WM_KEYUP,
            VK_Z as usize,
            0,
            None,
            (1280, 720),
            now,
            || None,
        );
        assert!(
            !ui.scoreboard_open,
            "VK_Z release must clear scoreboard even while capturing"
        );

        let r_n_up = process_window_message_with_nui(
            &mut ui,
            &mut tracker,
            NuiInputGate::default(),
            WM_KEYUP,
            VK_N as usize,
            0,
            None,
            (1280, 720),
            now,
            || None,
        );
        assert_eq!(r_n_up.command, Some(OverlayCommand::SetPtt(false)));

        // 3. WM_KEYUP for VK_F8 must ALWAYS be consumed even when console just closed.
        ui.console_open = false;
        let r_f8_up = process_window_message_with_nui(
            &mut ui,
            &mut tracker,
            NuiInputGate::default(),
            WM_KEYUP,
            VK_F8 as usize,
            0,
            None,
            (1280, 720),
            now,
            || None,
        );
        assert!(r_f8_up.consumed, "WM_KEYUP(VK_F8) must always be consumed");

        // 4. WM_KILLFOCUS clears scoreboard and emits SetPtt(false).
        ui.scoreboard_open = true;
        let r_kf = process_window_message_with_nui(
            &mut ui,
            &mut tracker,
            NuiInputGate::default(),
            WM_KILLFOCUS,
            0,
            0,
            None,
            (1280, 720),
            now,
            || None,
        );
        assert!(!ui.scoreboard_open);
        assert_eq!(r_kf.command, Some(OverlayCommand::SetPtt(false)));

        // 5. WebView2 AcceleratorKeyPressed forwarded messages toggle F8 and release NUI focus.
        let r_app_f8 = process_window_message_with_nui(
            &mut ui,
            &mut tracker,
            NuiInputGate {
                has_focus: true,
                ..NuiInputGate::default()
            },
            WM_APP_NUI_F8_TOGGLE,
            0,
            0,
            None,
            (1280, 720),
            now,
            || None,
        );
        assert!(r_app_f8.consumed && ui.console_open);

        let r_app_esc = process_window_message_with_nui(
            &mut ui,
            &mut tracker,
            NuiInputGate {
                has_focus: true,
                ..NuiInputGate::default()
            },
            WM_APP_NUI_SHIFT_ESC,
            0,
            0,
            None,
            (1280, 720),
            now,
            || None,
        );
        assert!(r_app_esc.consumed);
        assert_eq!(
            r_app_esc.command,
            Some(OverlayCommand::EmergencyReleaseNuiFocus)
        );
    }

    #[test]
    fn chat_hotkey_suppresses_delayed_t_without_eating_slash() {
        let mut ui = StandaloneOverlayUi::new("https://masterlist.example/servers");
        ui.enter_world();
        let mut tracker = InputTracker::default();
        let now = Instant::now();

        // Case A: delayed WM_CHAR('t') arrives AFTER WM_KEYUP(T) (low FPS race) — must be suppressed!
        let _ = process_window_message_with_nui(
            &mut ui,
            &mut tracker,
            NuiInputGate::default(),
            WM_KEYDOWN,
            VK_T as usize,
            1,
            None,
            (1920, 1080),
            now,
            || None,
        );
        assert!(ui.chat_open);
        let _ = process_window_message_with_nui(
            &mut ui,
            &mut tracker,
            NuiInputGate::default(),
            WM_KEYUP,
            VK_T as usize,
            0,
            None,
            (1920, 1080),
            now,
            || None,
        );
        let _ = process_window_message_with_nui(
            &mut ui,
            &mut tracker,
            NuiInputGate::default(),
            WM_CHAR,
            't' as usize,
            1,
            None,
            (1920, 1080),
            now,
            || None,
        );
        let _ = process_window_message_with_nui(
            &mut ui,
            &mut tracker,
            NuiInputGate::default(),
            WM_CHAR,
            '/' as usize,
            1,
            None,
            (1920, 1080),
            now,
            || None,
        );
        assert_eq!(ui.chat_input, "/");

        // Case B: synthetic/remapped chat open with NO WM_CHAR('t') — first '/' must NOT be eaten!
        ui.chat_open = false;
        ui.chat_input.clear();
        let _ = process_window_message_with_nui(
            &mut ui,
            &mut tracker,
            NuiInputGate::default(),
            WM_KEYDOWN,
            VK_T as usize,
            1,
            None,
            (1920, 1080),
            now,
            || None,
        );
        let _ = process_window_message_with_nui(
            &mut ui,
            &mut tracker,
            NuiInputGate::default(),
            WM_CHAR,
            '/' as usize,
            1,
            None,
            (1920, 1080),
            now,
            || None,
        );
        assert_eq!(ui.chat_input, "/");
    }

    fn chat_after(messages: &[(u32, usize)]) -> StandaloneOverlayUi {
        let mut ui = StandaloneOverlayUi::new("");
        ui.enter_world();
        ui.chat_open = true;
        let mut tracker = InputTracker::default();
        for &(msg, param) in messages {
            process_window_message(&mut ui, &mut tracker, msg, param, 1, Instant::now(), || {
                Some("paste".to_owned())
            });
        }
        ui
    }

    #[test]
    fn chat_sends_utf16_pairs_and_already_decoded_scalars() {
        let mut ui = chat_after(&[
            (WM_CHAR, 'Å' as usize),
            (WM_CHAR, 0xD83D),
            (WM_INPUT, 0),
            (WM_CHAR, 0xDE00),
            (WM_CHAR, '𐐀' as usize),
            (WM_CHAR, 'B' as usize),
        ]);
        assert!(matches!(ui.on_enter(), Some(OverlayCommand::SendChat(s)) if s == "Å😀𐐀B"));
    }

    #[test]
    fn chat_never_joins_surrogates_across_edits_or_focus_changes() {
        let high = (WM_CHAR, 0xD83D);
        let low = (WM_CHAR, 0xDE00);
        for (action, expected) in [
            ((WM_CHAR, 'x' as usize), "x😀"),
            ((WM_CHAR, '𐐀' as usize), "𐐀😀"),
            ((WM_CHAR, 13), "😀"),
            ((WM_KEYDOWN, VK_BACK as usize), "😀"),
            ((WM_KILLFOCUS, 0), "😀"),
        ] {
            let ui = chat_after(&[low, high, action, low, (WM_CHAR, 0xD800), high, low]);
            assert_eq!(ui.chat_input, expected);
        }
        let ui = chat_after(&[
            high,
            (WM_KEYDOWN, VK_ESCAPE as usize),
            (WM_KEYDOWN, VK_T as usize),
            low,
            high,
            (WM_KEYDOWN, VK_CONTROL as usize),
            (WM_KEYDOWN, VK_V as usize),
            (WM_KEYUP, VK_CONTROL as usize),
            low,
        ]);
        assert_eq!(ui.chat_input, "paste");
    }

    #[test]
    fn chat_accepts_a_surrogate_pair_only_if_all_four_bytes_fit() {
        for extra in ["", "x"] {
            let prefix = "Å".repeat(126) + extra;
            let messages: Vec<_> = format!("{prefix}😀")
                .encode_utf16()
                .map(|unit| (WM_CHAR, usize::from(unit)))
                .collect();
            let ui = chat_after(&messages);
            assert_eq!(
                ui.chat_input,
                if extra.is_empty() {
                    prefix + "😀"
                } else {
                    prefix
                }
            );
        }
    }

    #[test]
    fn ctrl_c_in_the_console_copies_and_types_nothing() {
        let mut ui = StandaloneOverlayUi::new("https://masterlist.example/servers");
        ui.enter_world();
        ui.toggle_console();
        ui.console_input = "status".to_owned();
        let mut tracker = InputTracker::default();
        let now = Instant::now();
        for (msg, wparam) in [
            (WM_KEYDOWN, VK_CONTROL as usize),
            (WM_KEYDOWN, VK_A as usize),
            (WM_KEYDOWN, VK_C as usize),
            (WM_CHAR, 3),
            (WM_KEYUP, VK_CONTROL as usize),
        ] {
            let out = process_window_message_with_nui(
                &mut ui,
                &mut tracker,
                NuiInputGate::default(),
                msg,
                wparam,
                1,
                None,
                (1920, 1080),
                now,
                || None,
            );
            assert!(out.consumed, "{msg:#x} {wparam:#x}");
        }
        let copied = crate::overlay_ui::TEST_CLIPBOARD.with(|c| c.borrow_mut().take());
        assert_eq!(copied.as_deref(), Some("status"));
        assert_eq!(ui.console_input, "status");
    }

    #[test]
    fn enter_that_sends_chat_swallows_its_key_up() {
        let mut ui = StandaloneOverlayUi::new("https://masterlist.example/servers");
        ui.enter_world();
        let mut tracker = InputTracker::default();
        let now = Instant::now();
        let mut send = |ui: &mut StandaloneOverlayUi, msg: u32, wparam: usize| {
            process_window_message_with_nui(
                ui,
                &mut tracker,
                NuiInputGate::default(),
                msg,
                wparam,
                1,
                None,
                (1920, 1080),
                now,
                || None,
            )
        };
        let _ = send(&mut ui, WM_KEYDOWN, VK_T as usize);
        let _ = send(&mut ui, WM_CHAR, 'h' as usize);
        let _ = send(&mut ui, WM_CHAR, 'i' as usize);
        let _ = send(&mut ui, WM_KEYDOWN, VK_RETURN as usize);
        assert!(!ui.chat_open);
        // The game must not see the release of the Enter that sent the message.
        assert!(send(&mut ui, WM_KEYUP, VK_RETURN as usize).consumed);
        // Later Enter releases reach the game again.
        assert!(!send(&mut ui, WM_KEYUP, VK_RETURN as usize).consumed);
    }

    #[test]
    fn u14_console_bound_to_text_key_does_not_steal_chat_or_nui_text_entry() {
        struct RestoreConsoleVk;
        impl Drop for RestoreConsoleVk {
            fn drop(&mut self) {
                BOUND_VK_CONSOLE.store(VK_F8, Ordering::Relaxed);
            }
        }
        let _restore = RestoreConsoleVk;
        const VK_K: u32 = b'K' as u32;
        BOUND_VK_CONSOLE.store(VK_K, Ordering::Relaxed);

        let mut ui = StandaloneOverlayUi::new("https://masterlist.example/servers");
        ui.enter_world();
        let mut tracker = InputTracker::default();
        let now = Instant::now();

        // 1. Open chat and type "ok": 'K' must NOT open the console or steal the character.
        ui.chat_open = true;
        for &(msg, wp) in &[
            (WM_KEYDOWN, b'O' as usize),
            (WM_CHAR, 'o' as usize),
            (WM_KEYDOWN, VK_K as usize),
            (WM_CHAR, 'k' as usize),
            (WM_KEYUP, VK_K as usize),
        ] {
            let _ = process_window_message_with_nui(
                &mut ui,
                &mut tracker,
                NuiInputGate::default(),
                msg,
                wp,
                1,
                None,
                (1920, 1080),
                now,
                || None,
            );
        }
        assert!(
            !ui.console_open,
            "text-entry key bound to console must not toggle console while typing in chat"
        );
        assert_eq!(ui.chat_input, "ok", "chat must receive 'k' without stealing");

        // 2. Focused NUI (e.g. NUI text input): 'K' must NOT toggle console, while F8 still does.
        ui.chat_open = false;
        let nui = NuiInputGate {
            has_focus: true,
            has_cursor: true,
            keep_input: false,
            game_paused: false,
        };
        let _ = process_window_message_with_nui(
            &mut ui,
            &mut tracker,
            nui,
            WM_KEYDOWN,
            VK_K as usize,
            1,
            None,
            (1920, 1080),
            now,
            || None,
        );
        assert!(
            !ui.console_open,
            "text-entry key bound to console must not steal focus from NUI"
        );
        // Unblockable F8 escape hatch still works even when NUI has focus.
        let _ = process_window_message_with_nui(
            &mut ui,
            &mut tracker,
            nui,
            WM_KEYDOWN,
            VK_F8 as usize,
            1,
            None,
            (1920, 1080),
            now,
            || None,
        );
        assert!(ui.console_open, "F8 must remain unblockable in NUI");
        // Close via F8.
        let _ = process_window_message_with_nui(
            &mut ui,
            &mut tracker,
            NuiInputGate::default(),
            WM_KEYDOWN,
            VK_F8 as usize,
            1,
            None,
            (1920, 1080),
            now,
            || None,
        );
        assert!(!ui.console_open);

        // 3. In-world (not in text entry): pressing 'K' opens console and suppresses its own WM_CHAR('k'),
        // then typing 'k' inside the open console types 'k' instead of closing the console.
        let _ = process_window_message_with_nui(
            &mut ui,
            &mut tracker,
            NuiInputGate::default(),
            WM_KEYDOWN,
            VK_K as usize,
            1,
            None,
            (1920, 1080),
            now,
            || None,
        );
        assert!(ui.console_open, "'K' should open console when not in text entry");
        let _ = process_window_message_with_nui(
            &mut ui,
            &mut tracker,
            NuiInputGate::default(),
            WM_CHAR,
            'k' as usize,
            1,
            None,
            (1920, 1080),
            now,
            || None,
        );
        assert_eq!(ui.console_input, "", "opener 'k' char must not leak into console input");
        let _ = process_window_message_with_nui(
            &mut ui,
            &mut tracker,
            NuiInputGate::default(),
            WM_KEYDOWN,
            VK_K as usize,
            1,
            None,
            (1920, 1080),
            now,
            || None,
        );
        let _ = process_window_message_with_nui(
            &mut ui,
            &mut tracker,
            NuiInputGate::default(),
            WM_CHAR,
            'k' as usize,
            1,
            None,
            (1920, 1080),
            now,
            || None,
        );
        assert!(ui.console_open, "typing 'k' inside console must not close console");
        assert_eq!(ui.console_input, "k");
    }

    #[test]
    fn console_binds_fire_once_per_press_and_never_while_typing_or_in_a_page() {
        let mut ui = StandaloneOverlayUi::new("https://americasm.tech");
        ui.enter_world();
        ui.execute_console_command(r#"bind keyboard G "say hi""#);
        let mut tracker = InputTracker::default();
        let press = |ui: &mut StandaloneOverlayUi, tracker: &mut InputTracker, nui, lparam| {
            process_window_message_with_nui(
                ui,
                tracker,
                nui,
                WM_KEYDOWN,
                b'G' as usize,
                lparam,
                Some((1280, 720)),
                (1280, 720),
                Instant::now(),
                || None,
            )
        };
        let idle = NuiInputGate::default();
        let hi = Some(OverlayCommand::SendChat("hi".to_owned()));
        let first = press(&mut ui, &mut tracker, idle, 0);
        assert_eq!(first.command, hi);
        assert!(!first.consumed, "the game still gets the key");
        // Held down: Windows repeats the message with the previous-state bit set.
        assert_eq!(press(&mut ui, &mut tracker, idle, 1 << 30).command, None);
        ui.console_open = true;
        assert_eq!(press(&mut ui, &mut tracker, idle, 0).command, None);
        ui.console_open = false;
        ui.chat_open = true;
        assert_eq!(press(&mut ui, &mut tracker, idle, 0).command, None);
        ui.chat_open = false;
        let page = NuiInputGate {
            has_focus: true,
            ..NuiInputGate::default()
        };
        assert_eq!(press(&mut ui, &mut tracker, page, 0).command, None);
        assert_eq!(press(&mut ui, &mut tracker, idle, 0).command, hi);
    }
}
