//! Native Win32 screens: Setup (install, update, repair, uninstall), the Play launcher window,
//! Quick Play (saved servers and direct connect), COM `IFileOpenDialog` / `IShellLinkW` wrappers,
//! and parent console attachment for CLI mode.
//!
//! Flat design: solid fills and 1px borders only, no gradients or glows. Every screen scales with
//! the monitor's DPI, works with the keyboard (Tab, Enter, Esc, Space) and explains errors in
//! plain words with a way to retry.
//!
//! All Win32/COM `unsafe` calls are strictly confined to this module behind safe Rust wrappers.

#![allow(unsafe_code)]

use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr::{null, null_mut};
use std::sync::mpsc;
use std::thread;

use americasm_installer::{
    AppDataLayout, ConnectTarget, FolderInspection, FolderValidation, FriendlyError,
    LauncherConfig, PLAY_SHORTCUT_FILENAME, START_MENU_SUBDIR, ShortcutSpec, SignedInstallState,
    WizardAction, WizardMode, WizardOutcome, WizardPage, WizardState, auto_detect_install_dirs,
    build_game_launch_spec_with_appdata, build_shortcut_specs, cleanup_stale_old_files,
    default_saved_path_file, friendly_error, host_display_name, inspect_folder_for_wizard,
    inspect_install, inspect_signed_install_state, launch_watch, load_saved_install_path,
    perform_signed_github_update_with_progress, prepare_isolated_launch_dirs_with_appdata, program,
    read_appdata_launcher_config, read_launcher_config, refresh_keeps_shortcut,
    resolve_active_appdata_for_target, resolve_effective_launch_settings, resolve_release_pubkey,
    save_install_path, shortcut_belongs_to, uninstall, write_launcher_config,
};
use anyhow::{Context, Result};
use windows::Win32::Foundation::HWND as WinHwnd;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx, CoTaskMemFree, CoUninitialize, IPersistFile,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Programs, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS,
    FileOpenDialog, IFileOpenDialog, IShellItem, IShellLinkW, KF_FLAG_DEFAULT,
    SHCreateItemFromParsingName, SHGetKnownFolderPath, SIGDN_FILESYSPATH, ShellLink,
};
use windows::core::{HSTRING, Interface, PCWSTR};
use windows_sys::Win32::Foundation::{
    COLORREF, GlobalFree, HWND, INVALID_HANDLE_VALUE, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW,
    CreatePen, CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect,
    GetTextExtentPoint32W, HBRUSH, HFONT, InvalidateRect, PAINTSTRUCT, PS_SOLID, Polygon,
    Rectangle, SRCCOPY, ScreenToClient, SelectObject, SetBkColor, SetBkMode, SetTextColor,
    TRANSPARENT,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_UNKNOWN, GetFileType};
use windows_sys::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows_sys::Win32::UI::Controls::{EM_SETCUEBANNER, EM_SETSEL, WM_MOUSELEAVE};
use windows_sys::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForSystem, GetDpiForWindow};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, ReleaseCapture, SetCapture, SetFocus, TME_LEAVE, TRACKMOUSEEVENT,
    TrackMouseEvent, VK_CONTROL, VK_DOWN, VK_ESCAPE, VK_RETURN, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    DrawIconEx, EN_CHANGE, EN_KILLFOCUS, EN_SETFOCUS, GWLP_USERDATA, GetClientRect, GetMessageW,
    GetParent, GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW, HICON, HMENU, HTCAPTION,
    HTCLIENT, IDC_ARROW, IDC_HAND, IMAGE_ICON, KillTimer, LR_SHARED, LoadCursorW, LoadImageW, MSG,
    MoveWindow, PostMessageW, PostQuitMessage, RegisterClassExW, SPI_GETWORKAREA, SW_HIDE, SW_SHOW,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SendMessageW, SetCursor, SetForegroundWindow,
    SetTimer, SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow, SystemParametersInfoW,
    TranslateMessage, WM_APP, WM_CHAR, WM_CLOSE, WM_COMMAND, WM_CREATE, WM_CTLCOLOREDIT,
    WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_NCCREATE, WM_NCHITTEST, WM_PAINT, WM_SETCURSOR, WM_SETFONT, WM_SETICON,
    WM_TIMER, WNDCLASSEXW, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN, WS_MINIMIZEBOX, WS_OVERLAPPED,
    WS_POPUP, WS_SYSMENU, WS_TABSTOP,
};

// -----------------------------------------------------------------------------
// Color tokens (unified AmericasM Logo Palette derived from americasm-logo.svg)
// -----------------------------------------------------------------------------

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

const COL_BG_TOPBAR: COLORREF = rgb(23, 26, 33);
const COL_BG_CANVAS: COLORREF = rgb(27, 34, 44);
const COL_BG_SURFACE: COLORREF = rgb(35, 44, 57);
const COL_BG_SURFACE_HOVER: COLORREF = rgb(42, 53, 69);
const COL_BG_INSET: COLORREF = rgb(14, 19, 25);
const COL_BORDER: COLORREF = rgb(46, 58, 75);
const COL_BORDER_SUBTLE: COLORREF = rgb(35, 44, 58);
const COL_WHITE: COLORREF = rgb(255, 255, 255);
const COL_TEXT_PRIMARY: COLORREF = rgb(240, 244, 248);
const COL_TEXT_SECONDARY: COLORREF = rgb(206, 218, 230);
const COL_TEXT_MUTED: COLORREF = rgb(154, 176, 196);
const COL_BRAND_GREEN: COLORREF = rgb(91, 142, 28);
const COL_BRAND_GREEN_HI: COLORREF = rgb(115, 179, 36);
const COL_ACCENT_PLAY: COLORREF = rgb(76, 122, 23);
const COL_ACCENT_PLAY_HOVER: COLORREF = rgb(91, 142, 28);
const COL_ACCENT_PLAY_PRESS: COLORREF = rgb(62, 102, 18);
const COL_ACCENT_BLUE: COLORREF = rgb(112, 184, 240);
const COL_STATUS_OK: COLORREF = rgb(88, 206, 130);
const COL_STATUS_WARN: COLORREF = rgb(236, 180, 62);
const COL_STATUS_DANGER: COLORREF = rgb(245, 134, 128);
const COL_STATUS_DANGER_HOVER: COLORREF = rgb(252, 158, 152);

#[path = "cover.rs"]
mod cover;
#[path = "launcher/mod.rs"]
mod launcher;

const DWMWA_BORDER_COLOR_ATTR: u32 = 34;
const DWMWA_CAPTION_COLOR_ATTR: u32 = 35;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DT_LEFT: u32 = 0x0000_0000;
const DT_CENTER: u32 = 0x0000_0001;
const DT_RIGHT: u32 = 0x0000_0002;
const DT_VCENTER: u32 = 0x0000_0004;
const DT_WORDBREAK: u32 = 0x0000_0010;
const DT_SINGLELINE: u32 = 0x0000_0020;
const DT_NOPREFIX: u32 = 0x0000_0800;
const DT_EDITCONTROL: u32 = 0x0000_2000;
const DT_PATH_ELLIPSIS: u32 = 0x0000_4000;
const DT_END_ELLIPSIS: u32 = 0x0000_8000;
const ES_AUTOHSCROLL: u32 = 0x0080;
const CF_UNICODETEXT_FORMAT: u32 = 13;

/// Windows' built-in icon font (Windows 10 and 11): crisp, anti-aliased glyphs at any DPI.
const ICON_FONT_FACE: &str = "Segoe MDL2 Assets";
const ICON_CHECK: &str = "\u{E73E}";
const ICON_COMPLETED: &str = "\u{E930}";
const ICON_ERROR: &str = "\u{E783}";

const WM_APP_WORKER_EVENT: u32 = WM_APP + 1;
const WM_APP_VALIDATION_DONE: u32 = WM_APP + 2;
const WM_APP_DETECT_DONE: u32 = WM_APP + 3;
const TIMER_SMOOTH_PROGRESS: usize = 1;
const TIMER_VALIDATE_DEBOUNCE: usize = 2;
const VALIDATE_DEBOUNCE_MS: u32 = 160;
const EDIT_PATH_ID: i32 = 1001;

// -----------------------------------------------------------------------------
// Parent Console Attachment for Explicit CLI Invocations
// -----------------------------------------------------------------------------

/// Attaches to the parent console ONLY when standard output/error are NOT already redirected
/// (e.g. piped by scripts or `Command::output()`) so interactive terminal CLI invocations print
/// cleanly while double-clicking `AmericasM-Setup.exe` or `--launch` opens ZERO console window.
/// Returns `true` when output reaches a console or a pipe: started from a terminal or a script,
/// not from Explorer or Settings.
pub fn attach_parent_console_if_needed() -> bool {
    unsafe {
        let out_h = GetStdHandle(STD_OUTPUT_HANDLE);
        let err_h = GetStdHandle(STD_ERROR_HANDLE);
        let out_redirected = !out_h.is_null()
            && out_h != INVALID_HANDLE_VALUE
            && GetFileType(out_h) != FILE_TYPE_UNKNOWN;
        let err_redirected = !err_h.is_null()
            && err_h != INVALID_HANDLE_VALUE
            && GetFileType(err_h) != FILE_TYPE_UNKNOWN;
        if !out_redirected && !err_redirected {
            return AttachConsole(ATTACH_PARENT_PROCESS) != 0;
        }
        true
    }
}

// -----------------------------------------------------------------------------
// COM Wrappers: Modern IFileOpenDialog, Known Folders, IShellLinkW Shortcuts
// -----------------------------------------------------------------------------

struct ComGuard(bool);

impl ComGuard {
    fn init() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        Self(hr.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn pick_folder_modern(owner: HWND, initial_dir: Option<&Path>) -> Option<PathBuf> {
    pick_folder_titled(
        owner,
        initial_dir,
        "Select your launcher folder (VODKA, larp, Hyperport, OceanDrive or Ravana)",
    )
}

/// The folder dialog with its own title.
fn pick_folder_titled(owner: HWND, initial_dir: Option<&Path>, title: &str) -> Option<PathBuf> {
    let _com = ComGuard::init();
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts = dialog.GetOptions().ok()?;
        dialog
            .SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST)
            .ok()?;
        let title = HSTRING::from(title);
        let _ = dialog.SetTitle(PCWSTR(title.as_ptr()));

        if let Some(dir) = initial_dir
            && dir.is_dir()
        {
            let dir_h = HSTRING::from(dir.as_os_str());
            if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&dir_h, None) {
                let _ = dialog.SetFolder(&item);
            }
        }

        if dialog.Show(Some(WinHwnd(owner))).is_err() {
            return None;
        }
        let result = dialog.GetResult().ok()?;
        let pwstr = result.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let text = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.as_ptr().cast()));
        text.map(PathBuf::from).filter(|p| p.is_dir())
    }
}

/// Asks where the game is installed, when nothing on this PC says so. The folder must hold the
/// game executable: a wrong pick is explained and the question asked again. `None` when the
/// player cancels. The boxes belong to `owner` (the window that started the game), which stays
/// disabled meanwhile, so nothing stacks up behind them.
fn ask_for_game_folder(owner: HWND) -> Option<PathBuf> {
    let mut text = "Setup could not find your game files. Choose the folder that holds \
                    game_scarlett_master.exe."
        .to_owned();
    loop {
        show_info_box_owned(owner, "AmericasM needs your game files folder", &text);
        let chosen = pick_folder_titled(
            owner,
            None,
            "Select your game files folder (holds game_scarlett_master.exe)",
        )?;
        if americasm_installer::game_dir::is_game_dir(&chosen) {
            return Some(chosen);
        }
        text = format!(
            "game_scarlett_master.exe is not in\n{}\n\nChoose the folder that holds it.",
            chosen.display()
        );
    }
}

/// Asks for one file with the Windows file dialog.
fn pick_file_modern(owner: HWND, title: &str) -> Option<PathBuf> {
    let _com = ComGuard::init();
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts = dialog.GetOptions().ok()?;
        dialog
            .SetOptions(opts | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST)
            .ok()?;
        let title = HSTRING::from(title);
        let _ = dialog.SetTitle(PCWSTR(title.as_ptr()));
        if let Some(desk) = known_desktop_dir() {
            let dir_h = HSTRING::from(desk.as_os_str());
            if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&dir_h, None) {
                let _ = dialog.SetFolder(&item);
            }
        }
        if dialog.Show(Some(WinHwnd(owner))).is_err() {
            return None;
        }
        let result = dialog.GetResult().ok()?;
        let pwstr = result.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let text = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.as_ptr().cast()));
        text.map(PathBuf::from).filter(|p| p.is_file())
    }
}

fn known_desktop_dir() -> Option<PathBuf> {
    unsafe {
        let pwstr = SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DEFAULT, None).ok()?;
        let text = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.as_ptr().cast()));
        text.map(PathBuf::from)
    }
}

fn known_start_menu_programs_dir() -> Option<PathBuf> {
    unsafe {
        let pwstr = SHGetKnownFolderPath(&FOLDERID_Programs, KF_FLAG_DEFAULT, None).ok()?;
        let text = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.as_ptr().cast()));
        text.map(PathBuf::from)
    }
}

fn create_windows_shortcut(spec: &ShortcutSpec) -> Result<()> {
    let _com = ComGuard::init();
    if let Some(parent) = spec.link_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create shortcut folder '{}'", parent.display()))?;
    }
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
            .context("CoCreateInstance(ShellLink)")?;
        let target_h = HSTRING::from(spec.target_exe.as_os_str());
        let args_h = HSTRING::from(&spec.arguments);
        let work_h = HSTRING::from(spec.working_dir.as_os_str());
        let icon_h = HSTRING::from(spec.icon_path.as_os_str());
        let desc_h = HSTRING::from(&spec.description);

        link.SetPath(PCWSTR(target_h.as_ptr()))
            .context("IShellLinkW::SetPath")?;
        link.SetArguments(PCWSTR(args_h.as_ptr()))
            .context("IShellLinkW::SetArguments")?;
        link.SetWorkingDirectory(PCWSTR(work_h.as_ptr()))
            .context("IShellLinkW::SetWorkingDirectory")?;
        link.SetIconLocation(PCWSTR(icon_h.as_ptr()), spec.icon_index)
            .context("IShellLinkW::SetIconLocation")?;
        link.SetDescription(PCWSTR(desc_h.as_ptr()))
            .context("IShellLinkW::SetDescription")?;

        let persist: IPersistFile = link.cast().context("QueryInterface(IPersistFile)")?;
        let link_h = HSTRING::from(spec.link_path.as_os_str());
        persist
            .Save(PCWSTR(link_h.as_ptr()), true)
            .with_context(|| format!("save shortcut '{}'", spec.link_path.display()))?;
    }
    Ok(())
}

/// Points the Desktop and Start menu shortcuts of the install in `target_dir` at
/// `AmericasM.exe` (earlier versions started `AmericasM-Setup.exe`). Shortcuts that already
/// start this folder are rewritten and a missing Start menu entry is added back (see
/// `refresh_keeps_shortcut`). Returns how many were written.
pub fn refresh_own_shortcuts(target_dir: &Path) -> usize {
    let all = americasm_installer::InstallOptions {
        create_desktop_shortcut: true,
        create_start_menu_shortcut: true,
        ..americasm_installer::InstallOptions::default()
    };
    let programs = known_start_menu_programs_dir();
    build_shortcut_specs(
        target_dir,
        &all,
        known_desktop_dir().as_deref(),
        programs.as_deref(),
    )
    .iter()
    .filter(|s| refresh_keeps_shortcut(s, target_dir, programs.as_deref()))
    .filter(|s| create_windows_shortcut(s).is_ok())
    .count()
}

/// Removes the Desktop and Start menu shortcuts of the install in `target_dir`. Shortcuts that
/// start another AmericasM install are left alone.
pub fn remove_user_shortcuts(target_dir: &Path) {
    if let Some(desktop) = known_desktop_dir() {
        let link = desktop.join(PLAY_SHORTCUT_FILENAME);
        if shortcut_belongs_to(&link, target_dir) {
            let _ = std::fs::remove_file(link);
        }
    }
    if let Some(programs) = known_start_menu_programs_dir() {
        let dir = programs.join(START_MENU_SUBDIR);
        let link = dir.join(PLAY_SHORTCUT_FILENAME);
        if shortcut_belongs_to(&link, target_dir) {
            let _ = std::fs::remove_file(link);
            // Only removed when empty.
            let _ = std::fs::remove_dir(&dir);
        }
    }
}

// -----------------------------------------------------------------------------
// Silent Game Spawner (Zero Console Flash, LARP_MP=0, Isolated data-mp\)
// -----------------------------------------------------------------------------

/// The game of this folder already runs: the launcher switched to its window instead of
/// starting a second copy.
#[derive(Debug)]
pub struct GameAlreadyRunning;

impl std::fmt::Display for GameAlreadyRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The game is already running.")
    }
}

impl std::error::Error for GameAlreadyRunning {}

/// Pure in-memory case-insensitive path comparison (never touches disk during `WM_PAINT`).
fn paths_equal_ignore_case(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        p.to_string_lossy()
            .trim()
            .trim_end_matches(['\\', '/'])
            .replace('/', "\\")
            .to_lowercase()
    };
    norm(a) == norm(b)
}

/// `true` when two program paths name the same file (case and slashes ignored).
fn same_program_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        std::fs::canonicalize(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .replace('/', "\\")
            .to_lowercase()
    };
    norm(a) == norm(b)
}

/// A visible top-level window of a running `exe` (the same file), if there is one.
fn running_program_window(exe: &Path) -> Option<HWND> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible,
    };

    struct Search<'a> {
        exe: &'a Path,
        own_pid: u32,
        found: HWND,
    }
    unsafe extern "system" fn each(hwnd: HWND, lparam: LPARAM) -> windows_sys::core::BOOL {
        let search = unsafe { &mut *(lparam as *mut Search) };
        if unsafe { IsWindowVisible(hwnd) } == 0 {
            return 1;
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
        if pid == 0 || pid == search.own_pid {
            return 1;
        }
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return 1;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = unsafe {
            QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &raw mut len)
        };
        unsafe { CloseHandle(process) };
        if ok != 0 {
            let path = PathBuf::from(String::from_utf16_lossy(&buf[..len as usize]));
            if same_program_path(&path, search.exe) {
                search.found = hwnd;
                return 0;
            }
        }
        1
    }

    let mut search = Search {
        exe,
        own_pid: std::process::id(),
        found: null_mut(),
    };
    unsafe { EnumWindows(Some(each), (&raw mut search) as LPARAM) };
    (!search.found.is_null()).then_some(search.found)
}

/// Shows `hwnd` (restored if minimised) in front of other windows.
fn bring_to_front(hwnd: HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, SW_RESTORE};
    unsafe {
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        }
        SetForegroundWindow(hwnd);
    }
}

/// A game the launcher started: its process, the multiplayer data folder where the mod reports
/// how far the start got, and the log that gets the game's output.
pub struct LaunchedGame {
    pub child: std::process::Child,
    pub data_dir: Option<PathBuf>,
    pub log_file: PathBuf,
    pub started: std::time::SystemTime,
}

/// Spawns `larp.exe` silently with optional `AMERICASM_SERVER` forwarded from a validated
/// `americasm://connect/` deep link (never touches SP `data\`), resolving effective settings
/// consistently across Play, Quick Play, and deep links.
pub fn spawn_game_silent_with_server(
    owner: HWND,
    target_dir: &Path,
    connect_target: Option<&ConnectTarget>,
) -> Result<LaunchedGame> {
    let settings = resolve_effective_launch_settings(target_dir, connect_target.is_some());
    spawn_game_silent_with_options(owner, target_dir, connect_target, settings.series_s_mode)
}

/// Spawns `larp.exe` silently with optional `AMERICASM_SERVER` and optional Series S Mode
/// (`--console series-s`, else `--console series-x`), strictly isolated in `data-mp\`.
pub fn spawn_game_silent_with_options(
    owner: HWND,
    target_dir: &Path,
    connect_target: Option<&ConnectTarget>,
    series_s_mode: bool,
) -> Result<LaunchedGame> {
    let appdata = resolve_active_appdata_for_target(target_dir, connect_target.is_some());
    spawn_game_silent_with_appdata(
        owner,
        target_dir,
        connect_target,
        series_s_mode,
        appdata.as_ref(),
    )
}

/// Release key given with `--pubkey` for this run, used by the check before every launch.
static LAUNCH_PUBKEY_OVERRIDE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Records the `--pubkey` of this run for the launch check.
pub fn set_launch_pubkey_override(pubkey: Option<&str>) {
    if let Some(pk) = pubkey.map(str::trim).filter(|s| !s.is_empty()) {
        let _ = LAUNCH_PUBKEY_OVERRIDE.set(pk.to_owned());
    }
}

/// Before a launch: any interrupted update must cleanly recover first, then the files the game
/// will load must match the installed release signatures (`verify_installed_release`). Unresolved
/// update recovery or a signature mismatch refuses the launch without destroying recovery state,
/// unless the developer switch `AMERICASM_ALLOW_UNVERIFIED_LAUNCH=1` is set (which skips only
/// signature verification, never an unresolved update transaction).
fn check_installed_files_before_launch(target_dir: &Path) -> Result<()> {
    americasm_installer::ensure_update_recovered_for(target_dir, "launch")?;
    if americasm_installer::unverified_launch_allowed() {
        return Ok(());
    }
    let pubkey = resolve_release_pubkey(LAUNCH_PUBKEY_OVERRIDE.get().map(String::as_str))
        .context("invalid Ed25519 release public key")?;
    americasm_installer::verify_installed_release(target_dir, &pubkey).map_err(|e| {
        anyhow::anyhow!("{e}. Open Setup and choose Repair to download a fresh copy.")
    })?;
    Ok(())
}

/// Spawns `larp.exe` silently with an explicit optional [`AppDataLayout`] (used by Quick-Play Hub
/// and deep-link launches so `LARP_DATA_DIR`, `AMERICASM_DATA_DIR`, and `americasm-play.log`
/// strictly follow AppData mode when active).
pub fn spawn_game_silent_with_appdata(
    owner: HWND,
    target_dir: &Path,
    connect_target: Option<&ConnectTarget>,
    series_s_mode: bool,
    appdata_layout: Option<&AppDataLayout>,
) -> Result<LaunchedGame> {
    check_installed_files_before_launch(target_dir)?;
    // VODKA's zip has no D3D12 runtime: say so now, not after the game window closes.
    if let Some(host) = americasm_installer::host::detect_host(target_dir) {
        americasm_installer::host::check_host_runtimes(&host)?;
    }
    // A host that ships no `configure.cmd` (VODKA) leaves `game-dir.txt` to us: find the game
    // folder, or offer an explicit repair choice when an existing `game-dir.txt` is unusable
    // (preserving the original until the replacement verifies). Never discard Unusable/Cancelled.
    match americasm_installer::game_dir::resolve_game_dir_for_launch(
        target_dir,
        || ask_for_game_folder(owner),
        |host_name, file_path, recorded| {
            let current = recorded.unwrap_or("<empty or unreadable>");
            let prompt = format!(
                "{host_name} cannot start because '{}' points to an unusable game files folder:\n\n{current}\n\nChoose the folder that holds game_scarlett_master.exe to repair it? Your original file will be kept as a backup first.",
                file_path.display()
            );
            if ask_yes_no(owner, "Repair game files folder setting", &prompt) {
                ask_for_game_folder(owner)
            } else {
                None
            }
        },
    )
    .context("prepare game-dir.txt for launch")?
    {
        americasm_installer::game_dir::GameDirLaunchCheck::Ready
        | americasm_installer::game_dir::GameDirLaunchCheck::Healed(_)
        | americasm_installer::game_dir::GameDirLaunchCheck::Repaired { .. } => {}
        americasm_installer::game_dir::GameDirLaunchCheck::NeedsRepair {
            host_name,
            file_path,
            recorded_value,
        } => {
            let detail = recorded_value
                .as_deref()
                .map(|v| format!(" (currently '{v}')"))
                .unwrap_or_default();
            anyhow::bail!(
                "{host_name} cannot start because '{}' is unusable{detail}; the existing file was left intact",
                file_path.display()
            );
        }
        americasm_installer::game_dir::GameDirLaunchCheck::Cancelled {
            host_name,
            file_path,
        } => {
            anyhow::bail!(
                "{host_name} needs '{}' pointing to your game files folder before launching",
                file_path.display()
            );
        }
    }
    let mut spec = build_game_launch_spec_with_appdata(
        target_dir,
        connect_target,
        series_s_mode,
        appdata_layout,
    )
    .context("prepare isolated MP launch spec")?;
    // A second copy of the game would fight the first over its files: switch to the running one.
    if let Some(window) = running_program_window(&spec.larp_exe) {
        bring_to_front(window);
        return Err(GameAlreadyRunning.into());
    }
    prepare_isolated_launch_dirs_with_appdata(target_dir, appdata_layout)
        .context("prepare isolated data-mp directories")?;
    // The host's own picture settings (upscaler, frame generation, ...) come along (#38).
    let host_settings = match (
        americasm_installer::host::detect_host(target_dir),
        spec.env.get("AMERICASM_DATA_DIR").map(PathBuf::from),
    ) {
        (Some(host), Some(mp_data)) => Some(americasm_installer::host_settings::apply(
            target_dir,
            &host,
            &mp_data,
            std::env::var_os("APPDATA").map(PathBuf::from).as_deref(),
            &mut spec.env,
        )),
        _ => None,
    };

    let mut log_out = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&spec.log_file)
        .with_context(|| format!("open launch log '{}'", spec.log_file.display()))?;
    if let Some(line) = host_settings {
        use std::io::Write as _;
        let _ = writeln!(log_out, "[americasm-launcher] {line}");
    }
    let log_err = log_out.try_clone().context("clone launch log handle")?;

    let mut cmd = Command::new(&spec.larp_exe);
    cmd.current_dir(&spec.working_dir);
    cmd.args(&spec.args);
    // Strip inherited LARP_* and host-prefix variables (SP settings never leak into MP) and a
    // stray host-UI flag (it would switch AmericasM off).
    for (k, _) in std::env::vars() {
        if americasm_installer::wizard::is_inherited_env_to_strip(&k, &spec.env_prefix) {
            cmd.env_remove(&k);
        }
    }
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::from(log_out));
    cmd.stderr(Stdio::from(log_err));
    cmd.creation_flags(CREATE_NO_WINDOW);

    let started = std::time::SystemTime::now();
    let child = cmd
        .spawn()
        .with_context(|| format!("launch '{}'", spec.larp_exe.display()))?;
    Ok(LaunchedGame {
        child,
        data_dir: spec.env.get("AMERICASM_DATA_DIR").map(PathBuf::from),
        log_file: spec.log_file,
        started,
    })
}

// -----------------------------------------------------------------------------
// Shared Win32 / GDI Helpers
// -----------------------------------------------------------------------------

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn to_wide_path(p: &Path) -> Vec<u16> {
    p.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn scale(px: i32, dpi: u32) -> i32 {
    (px * dpi as i32 + 48) / 96
}

fn mk_rect(x: i32, y: i32, w: i32, h: i32) -> RECT {
    RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    }
}

fn inflate(r: &RECT, d: i32) -> RECT {
    RECT {
        left: r.left - d,
        top: r.top - d,
        right: r.right + d,
        bottom: r.bottom + d,
    }
}

fn pt_in_rect(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn lparam_point(lparam: LPARAM) -> (i32, i32) {
    (
        (lparam & 0xFFFF) as i16 as i32,
        ((lparam >> 16) & 0xFFFF) as i16 as i32,
    )
}

unsafe fn apply_dark_titlebar(hwnd: HWND) {
    let dark: u32 = 1;
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            (&raw const dark).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    };
    let caption = COL_BG_TOPBAR;
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR_ATTR,
            (&raw const caption).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    };
    let border = COL_BORDER;
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR_ATTR,
            (&raw const border).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    };
}

unsafe fn load_app_icon(hinstance: *mut core::ffi::c_void, size: i32) -> HICON {
    // Win32 MAKEINTRESOURCEW(1) — resource ID 1 embedded by americasm-setup.rc.
    let icon_id = std::ptr::without_provenance::<u16>(1);
    unsafe { LoadImageW(hinstance, icon_id, IMAGE_ICON, size, size, LR_SHARED) as HICON }
}

/// Outer window size for a client area of `w`×`h` logical pixels at `dpi`.
fn outer_window_size(w: i32, h: i32, style: u32, dpi: u32) -> (i32, i32) {
    let mut r = mk_rect(0, 0, scale(w, dpi), scale(h, dpi));
    unsafe {
        AdjustWindowRectExForDpi(&raw mut r, style, 0, 0, dpi);
    }
    (r.right - r.left, r.bottom - r.top)
}

/// Top-left corner that centers a `w`×`h` window in the primary work area.
fn centered_origin(w: i32, h: i32) -> (i32, i32) {
    let mut work = mk_rect(0, 0, 1920, 1080);
    unsafe {
        let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut work).cast(), 0);
    }
    (
        work.left + ((work.right - work.left) - w).max(0) / 2,
        work.top + ((work.bottom - work.top) - h).max(0) / 2,
    )
}

/// Moves a window to the rectangle Windows suggests in `WM_DPICHANGED`.
unsafe fn apply_suggested_rect(hwnd: HWND, lparam: LPARAM) {
    if lparam == 0 {
        return;
    }
    let r = unsafe { &*(lparam as *const RECT) };
    unsafe {
        SetWindowPos(
            hwnd,
            null_mut(),
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// Resizes a freshly created window when it landed on a monitor whose DPI differs from the
/// system DPI used to size it.
unsafe fn fit_window_to_dpi(hwnd: HWND, client_w: i32, client_h: i32, style: u32, dpi: u32) {
    let (w, h) = outer_window_size(client_w, client_h, style, dpi);
    unsafe {
        SetWindowPos(
            hwnd,
            null_mut(),
            0,
            0,
            w,
            h,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOMOVE,
        );
    }
}

/// Runs the message loop for one top-level window. Tab, Enter and Escape typed into a child
/// edit box go to the window itself, so the keyboard works the same everywhere; Ctrl+A selects
/// all text in an edit box. `arrow_child` also forwards Up/Down from that edit box.
unsafe fn run_window_loop(main: HWND, arrow_child: HWND) {
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    unsafe {
        while GetMessageW(&raw mut msg, null_mut(), 0, 0) > 0 {
            if !msg.hwnd.is_null() && msg.hwnd != main && GetParent(msg.hwnd) == main {
                if msg.message == WM_KEYDOWN
                    && msg.wParam == usize::from(b'A')
                    && GetKeyState(i32::from(VK_CONTROL)) < 0
                {
                    SendMessageW(msg.hwnd, EM_SETSEL, 0, -1);
                    continue;
                }
                if msg.message == WM_CHAR && msg.wParam == 1 {
                    // Ctrl+A character: already handled above; swallow it so the edit doesn't beep.
                    continue;
                }
                let forward = match msg.message {
                    WM_KEYDOWN => {
                        let vk = msg.wParam as u16;
                        matches!(vk, VK_TAB | VK_RETURN | VK_ESCAPE)
                            || (msg.hwnd == arrow_child && matches!(vk, VK_UP | VK_DOWN))
                    }
                    WM_CHAR => matches!(msg.wParam, 9 | 13 | 27),
                    _ => false,
                };
                if forward {
                    msg.hwnd = main;
                }
            }
            TranslateMessage(&raw const msg);
            DispatchMessageW(&raw const msg);
        }
    }
}

/// Puts `text` on the clipboard. Returns `false` when the clipboard is busy.
fn copy_text_to_clipboard(owner: HWND, text: &str) -> bool {
    let wide = to_wide(text);
    unsafe {
        if OpenClipboard(owner) == 0 {
            return false;
        }
        EmptyClipboard();
        let mut ok = false;
        let hmem = GlobalAlloc(GMEM_MOVEABLE, wide.len() * std::mem::size_of::<u16>());
        if !hmem.is_null() {
            let dst = GlobalLock(hmem).cast::<u16>();
            if !dst.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
                GlobalUnlock(hmem);
                ok = !SetClipboardData(CF_UNICODETEXT_FORMAT, hmem).is_null();
            }
            if !ok {
                GlobalFree(hmem);
            }
        }
        CloseClipboard();
        ok
    }
}

struct FontSet {
    title: HFONT,
    section: HFONT,
    body: HFONT,
    body_bold: HFONT,
    small: HFONT,
    micro: HFONT,
    mono: HFONT,
    icon_small: HFONT,
    icon: HFONT,
    icon_large: HFONT,
}

impl FontSet {
    fn create(dpi: u32) -> Self {
        let make = |face: &str, px: i32, weight: i32| -> HFONT {
            let face_w = to_wide(face);
            unsafe {
                CreateFontW(
                    -scale(px, dpi),
                    0,
                    0,
                    0,
                    weight,
                    0,
                    0,
                    0,
                    1,
                    0,
                    0,
                    CLEARTYPE_QUALITY as u32,
                    0,
                    face_w.as_ptr(),
                )
            }
        };
        Self {
            title: make("Segoe UI", 21, 600),
            section: make("Segoe UI", 15, 600),
            body: make("Segoe UI", 13, 400),
            body_bold: make("Segoe UI", 13, 600),
            small: make("Segoe UI", 12, 400),
            micro: make("Segoe UI", 11, 700),
            mono: make("Consolas", 12, 400),
            icon_small: make(ICON_FONT_FACE, 11, 400),
            icon: make(ICON_FONT_FACE, 15, 400),
            icon_large: make(ICON_FONT_FACE, 40, 400),
        }
    }
}

impl Drop for FontSet {
    fn drop(&mut self) {
        for f in [
            self.title,
            self.section,
            self.body,
            self.body_bold,
            self.small,
            self.micro,
            self.mono,
            self.icon_small,
            self.icon,
            self.icon_large,
        ] {
            if !f.is_null() {
                unsafe { DeleteObject(f) };
            }
        }
    }
}

unsafe fn fill_solid(hdc: *mut core::ffi::c_void, r: &RECT, col: COLORREF) {
    unsafe {
        let br = CreateSolidBrush(col);
        FillRect(hdc, r, br);
        DeleteObject(br);
    }
}

unsafe fn draw_flat_box(hdc: *mut core::ffi::c_void, r: &RECT, fill: COLORREF, border: COLORREF) {
    unsafe {
        let br = CreateSolidBrush(fill);
        let pen = CreatePen(PS_SOLID, 1, border);
        let old_br = SelectObject(hdc, br);
        let old_pen = SelectObject(hdc, pen);
        Rectangle(hdc, r.left, r.top, r.right, r.bottom);
        SelectObject(hdc, old_br);
        SelectObject(hdc, old_pen);
        DeleteObject(br);
        DeleteObject(pen);
    }
}

/// Draws a `t`-pixel outline (no fill) inside `r`.
unsafe fn draw_frame(hdc: *mut core::ffi::c_void, r: &RECT, col: COLORREF, t: i32) {
    unsafe {
        fill_solid(hdc, &mk_rect(r.left, r.top, r.right - r.left, t), col);
        fill_solid(
            hdc,
            &mk_rect(r.left, r.bottom - t, r.right - r.left, t),
            col,
        );
        fill_solid(hdc, &mk_rect(r.left, r.top, t, r.bottom - r.top), col);
        fill_solid(hdc, &mk_rect(r.right - t, r.top, t, r.bottom - r.top), col);
    }
}

unsafe fn draw_hline(hdc: *mut core::ffi::c_void, x1: i32, x2: i32, y: i32, col: COLORREF) {
    unsafe { fill_solid(hdc, &mk_rect(x1, y, x2 - x1, 1), col) };
}

unsafe fn draw_text(
    hdc: *mut core::ffi::c_void,
    font: HFONT,
    color: COLORREF,
    text: &str,
    mut rect: RECT,
    flags: u32,
) {
    unsafe {
        let old_font = SelectObject(hdc, font);
        SetBkMode(hdc, TRANSPARENT as i32);
        SetTextColor(hdc, color);
        let w = to_wide(text);
        DrawTextW(
            hdc,
            w.as_ptr(),
            (w.len() - 1) as i32,
            &raw mut rect,
            flags | DT_NOPREFIX,
        );
        SelectObject(hdc, old_font);
    }
}

unsafe fn measure_text(hdc: *mut core::ffi::c_void, font: HFONT, text: &str) -> i32 {
    unsafe {
        let old_font = SelectObject(hdc, font);
        let w = to_wide(text);
        let mut size = SIZE { cx: 0, cy: 0 };
        GetTextExtentPoint32W(hdc, w.as_ptr(), (w.len() - 1) as i32, &raw mut size);
        SelectObject(hdc, old_font);
        size.cx
    }
}

/// Draws the app icon, or a flat "A" emblem when no icon resource is available.
unsafe fn draw_brand_mark(hdc: *mut core::ffi::c_void, icon: HICON, x: i32, y: i32, size: i32) {
    if !icon.is_null() {
        unsafe {
            DrawIconEx(hdc, x, y, icon, size, size, 0, null_mut(), 0x0003);
        }
        return;
    }
    // The test executable and unpackaged builds may not carry the icon.
    // These are the six folds of assets/americasm-logo.svg in its 256px viewBox.
    for (color, points) in [
        (rgb(67, 108, 18), &[(148, 44), (126, 96), (138, 122)][..]),
        (
            COL_BRAND_GREEN,
            &[(148, 44), (182, 122), (138, 122), (126, 96)],
        ),
        (
            rgb(220, 226, 232),
            &[(82, 212), (104, 158), (144, 136), (156, 168)],
        ),
        (rgb(181, 192, 204), &[(82, 212), (104, 158), (112, 174)]),
        (
            COL_TEXT_PRIMARY,
            &[(144, 136), (196, 154), (218, 212), (174, 212), (156, 168)],
        ),
        (
            COL_TEXT_PRIMARY,
            &[(38, 212), (108, 44), (148, 44), (82, 212)],
        ),
    ] {
        let mut scaled = [POINT { x: 0, y: 0 }; 5];
        for (pt, (px, py)) in scaled.iter_mut().zip(points) {
            *pt = POINT {
                x: x + (px * size + 128) / 256,
                y: y + (py * size + 128) / 256,
            };
        }
        unsafe {
            let brush = CreateSolidBrush(color);
            let pen = CreatePen(PS_SOLID, 1, color);
            let old_b = SelectObject(hdc, brush);
            let old_p = SelectObject(hdc, pen);
            Polygon(hdc, scaled.as_ptr(), points.len() as i32);
            SelectObject(hdc, old_b);
            SelectObject(hdc, old_p);
            DeleteObject(brush);
            DeleteObject(pen);
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BtnKind {
    Primary,
    Secondary,
    Danger,
    Ghost,
}

#[derive(Clone, Copy, Default)]
struct BtnState {
    hovered: bool,
    pressed: bool,
    focused: bool,
    disabled: bool,
}

unsafe fn button_width(
    hdc: *mut core::ffi::c_void,
    fonts: &FontSet,
    label: &str,
    kind: BtnKind,
    dpi: u32,
) -> i32 {
    let text_w = unsafe { measure_text(hdc, fonts.body_bold, label) };
    if kind == BtnKind::Ghost {
        text_w + scale(24, dpi)
    } else {
        (text_w + scale(36, dpi)).max(scale(96, dpi))
    }
}

unsafe fn paint_button(
    hdc: *mut core::ffi::c_void,
    fonts: &FontSet,
    dpi: u32,
    r: &RECT,
    label: &str,
    kind: BtnKind,
    st: BtnState,
) {
    let (fill, border, text) = if st.disabled {
        (Some(COL_BG_INSET), COL_BORDER_SUBTLE, COL_TEXT_MUTED)
    } else {
        match kind {
            BtnKind::Primary => {
                let (f, b) = if st.pressed {
                    (COL_ACCENT_PLAY_PRESS, COL_ACCENT_PLAY_PRESS)
                } else if st.hovered {
                    (COL_ACCENT_PLAY_HOVER, COL_BRAND_GREEN_HI)
                } else {
                    (COL_ACCENT_PLAY, COL_BRAND_GREEN)
                };
                (Some(f), b, COL_WHITE)
            }
            BtnKind::Danger => {
                let f = if st.hovered || st.pressed {
                    COL_STATUS_DANGER_HOVER
                } else {
                    COL_STATUS_DANGER
                };
                (Some(f), f, COL_BG_INSET)
            }
            BtnKind::Secondary => {
                let f = if st.pressed {
                    COL_BG_INSET
                } else if st.hovered {
                    COL_BG_SURFACE_HOVER
                } else {
                    COL_BG_SURFACE
                };
                let b = if st.hovered {
                    COL_TEXT_MUTED
                } else {
                    COL_BORDER
                };
                (Some(f), b, COL_TEXT_PRIMARY)
            }
            BtnKind::Ghost => {
                if st.hovered || st.pressed {
                    (
                        Some(COL_BG_SURFACE_HOVER),
                        COL_BG_SURFACE_HOVER,
                        COL_TEXT_PRIMARY,
                    )
                } else {
                    (None, COL_BORDER, COL_ACCENT_BLUE)
                }
            }
        }
    };
    unsafe {
        if let Some(fill) = fill {
            draw_flat_box(hdc, r, fill, border);
        }
        draw_text(
            hdc,
            fonts.body_bold,
            text,
            label,
            *r,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        if st.focused {
            draw_frame(hdc, &inflate(r, scale(3, dpi)), COL_ACCENT_BLUE, 1);
        }
    }
}

/// Square checkbox; returns its rectangle.
unsafe fn paint_checkbox(
    hdc: *mut core::ffi::c_void,
    fonts: &FontSet,
    dpi: u32,
    x: i32,
    cy: i32,
    checked: bool,
    hovered: bool,
) -> RECT {
    let sz = scale(18, dpi);
    let r = mk_rect(x, cy - sz / 2, sz, sz);
    unsafe {
        if checked {
            draw_flat_box(hdc, &r, COL_ACCENT_BLUE, COL_ACCENT_BLUE);
            draw_text(
                hdc,
                fonts.icon_small,
                COL_BG_INSET,
                ICON_CHECK,
                r,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
        } else {
            draw_flat_box(
                hdc,
                &r,
                COL_BG_INSET,
                if hovered { COL_TEXT_MUTED } else { COL_BORDER },
            );
        }
    }
    r
}

/// Square radio marker (flat style): a filled inner square when selected.
unsafe fn paint_radio(
    hdc: *mut core::ffi::c_void,
    dpi: u32,
    x: i32,
    cy: i32,
    selected: bool,
    accent: COLORREF,
    hovered: bool,
) {
    let sz = scale(16, dpi);
    let r = mk_rect(x, cy - sz / 2, sz, sz);
    let border = if selected {
        accent
    } else if hovered {
        COL_TEXT_MUTED
    } else {
        COL_BORDER
    };
    unsafe {
        draw_flat_box(hdc, &r, COL_BG_INSET, border);
        if selected {
            let inset = scale(4, dpi);
            fill_solid(
                hdc,
                &mk_rect(
                    r.left + inset,
                    r.top + inset,
                    sz - inset * 2,
                    sz - inset * 2,
                ),
                accent,
            );
        }
    }
}

fn validation_color(v: &FolderValidation) -> COLORREF {
    match v {
        FolderValidation::Valid { .. } => COL_STATUS_OK,
        FolderValidation::NeedsAttention { .. } => COL_STATUS_WARN,
        FolderValidation::Invalid { .. } => COL_STATUS_DANGER,
    }
}

/// Which "Play AmericasM" shortcuts exist right now, in words.
fn shortcut_summary(target_dir: &Path) -> String {
    let desktop = desktop_shortcut_exists(target_dir);
    let start = known_start_menu_programs_dir().is_some_and(|d| {
        shortcut_belongs_to(
            &d.join(START_MENU_SUBDIR).join(PLAY_SHORTCUT_FILENAME),
            target_dir,
        )
    });
    match (desktop, start) {
        (true, true) => "Desktop and Start menu",
        (true, false) => "Desktop",
        (false, true) => "Start menu",
        (false, false) => "In the launcher folder only",
    }
    .to_owned()
}

fn desktop_shortcut_exists(target_dir: &Path) -> bool {
    known_desktop_dir()
        .is_some_and(|d| shortcut_belongs_to(&d.join(PLAY_SHORTCUT_FILENAME), target_dir))
}

/// A plain Windows message box with an information icon and OK.
fn show_info_box(title: &str, text: &str) {
    show_info_box_owned(null_mut(), title, text);
}

/// [`show_info_box`] owned by `owner`, which is disabled while it is shown.
fn show_info_box_owned(owner: HWND, title: &str, text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONINFORMATION, MB_OK, MessageBoxW};
    let title = to_wide(title);
    let text = to_wide(text);
    unsafe {
        MessageBoxW(
            owner,
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

/// A Windows Yes/No question; true on Yes.
fn ask_yes_no(owner: HWND, title: &str, text: &str) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        IDYES, MB_DEFBUTTON2, MB_ICONQUESTION, MB_YESNO, MessageBoxW,
    };
    let title = to_wide(title);
    let text = to_wide(text);
    unsafe {
        MessageBoxW(
            owner,
            text.as_ptr(),
            title.as_ptr(),
            MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
        ) == IDYES
    }
}

/// Seconds since the Unix epoch.
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Starts this program again on its Setup window, optionally pre-selecting `target`.
fn open_setup_window(target: Option<&Path>) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let mut cmd = Command::new(exe);
    cmd.arg("--setup");
    if let Some(dir) = target {
        cmd.arg("--target").arg(dir);
    }
    match cmd.spawn() {
        Ok(child) => {
            unsafe {
                AllowSetForegroundWindow(child.id());
            }
            true
        }
        Err(_) => false,
    }
}

// -----------------------------------------------------------------------------
// Setup Wizard: one-click install, manage (update / repair / uninstall), progress, result
// -----------------------------------------------------------------------------

const WIZARD_CLIENT_W: i32 = 680;
const WIZARD_CLIENT_H: i32 = 500;
const WIZARD_HEADER_H: i32 = 64;
const WIZARD_FOOTER_H: i32 = 68;
const WIZARD_PAD: i32 = 28;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ControlId {
    BtnPrimary,
    BtnClose,
    BtnBack,
    BtnPlay,
    BtnChangeFolder,
    BtnBrowse,
    BtnManage,
    BtnCopyDetails,
    ActionUpdate,
    ActionRepair,
    ActionUninstall,
    OptDesktop,
    OptStartMenu,
    OptAutoUpdate,
    OptPurgeDataMp,
    Candidate(usize),
    EditPath,
}

impl ControlId {
    fn shows_hand(self) -> bool {
        self != ControlId::EditPath
    }
}

#[derive(Clone, Copy)]
struct HitRegion {
    id: ControlId,
    rect: RECT,
}

enum WizardWorkerEvent {
    Progress(u8, String),
    Done(WizardOutcome),
}

struct WizardWindowState {
    hwnd: HWND,
    edit_hwnd: HWND,
    edit_bg_brush: HBRUSH,
    icon_small: HICON,
    dpi: u32,
    fonts: FontSet,
    wizard: WizardState,
    pubkey_override: Option<String>,
    force_install: bool,
    display_progress: f32,
    hits: Vec<HitRegion>,
    hovered: Option<ControlId>,
    pressed: Option<ControlId>,
    focus: Option<ControlId>,
    focus_visible: bool,
    tracking_mouse: bool,
    suppress_edit_change: bool,
    launch_after_close: bool,
    launch_just_updated: bool,
    open_hub_after_close: bool,
    candidate_tags: Vec<String>,
    details_copied: bool,
    shortcut_summary: String,
    validation_gen: u64,
    validation_pending: bool,
    pending_validate_dir: Option<PathBuf>,
    validation_tx: Option<mpsc::Sender<(u64, PathBuf)>>,
    detect_running: bool,
    auto_prefill_eligible: bool,
    user_edited_path: bool,
}

impl WizardWindowState {
    fn s(&self, px: i32) -> i32 {
        scale(px, self.dpi)
    }

    fn client_size(&self) -> (i32, i32) {
        let mut rc = mk_rect(0, 0, 0, 0);
        unsafe {
            GetClientRect(self.hwnd, &raw mut rc);
        }
        (rc.right - rc.left, rc.bottom - rc.top)
    }

    fn edit_frame_rect(&self, w: i32) -> RECT {
        let pad = self.s(WIZARD_PAD);
        let top = self.s(WIZARD_HEADER_H);
        let browse_w = self.s(116);
        mk_rect(
            pad,
            top + self.s(96),
            w - pad * 2 - browse_w - self.s(10),
            self.s(38),
        )
    }

    fn set_dpi(&mut self, dpi: u32) {
        if dpi == self.dpi {
            return;
        }
        self.dpi = dpi;
        let old = std::mem::replace(&mut self.fonts, FontSet::create(dpi));
        if !self.edit_hwnd.is_null() {
            unsafe {
                SendMessageW(self.edit_hwnd, WM_SETFONT, self.fonts.mono as WPARAM, 1);
            }
        }
        drop(old);
    }

    /// Shows the folder edit box on the folder page (inside its painted frame) and hides it
    /// everywhere else.
    fn sync_edit(&mut self) {
        if self.edit_hwnd.is_null() {
            return;
        }
        unsafe {
            if self.wizard.page == WizardPage::InstallFolder {
                let (w, _) = self.client_size();
                let f = self.edit_frame_rect(w);
                let eh = self.s(20);
                let ex = f.left + self.s(12);
                MoveWindow(
                    self.edit_hwnd,
                    ex,
                    f.top + (f.bottom - f.top - eh) / 2,
                    f.right - ex - self.s(10),
                    eh,
                    1,
                );
                let cur = self.read_edit_text();
                let want = self.wizard.target_dir.to_string_lossy().into_owned();
                if cur != want {
                    self.suppress_edit_change = true;
                    SetWindowTextW(self.edit_hwnd, to_wide(&want).as_ptr());
                    self.suppress_edit_change = false;
                }
                ShowWindow(self.edit_hwnd, SW_SHOW);
            } else {
                if GetFocus() == self.edit_hwnd {
                    SetFocus(self.hwnd);
                }
                ShowWindow(self.edit_hwnd, SW_HIDE);
            }
        }
    }

    fn read_edit_text(&self) -> String {
        if self.edit_hwnd.is_null() {
            return String::new();
        }
        unsafe {
            let len = GetWindowTextLengthW(self.edit_hwnd);
            if len <= 0 {
                return String::new();
            }
            let mut buf = vec![0u16; (len as usize) + 1];
            let got = GetWindowTextW(self.edit_hwnd, buf.as_mut_ptr(), buf.len() as i32);
            String::from_utf16_lossy(&buf[..got.max(0) as usize])
        }
    }

    fn focus_edit(&mut self) {
        if self.edit_hwnd.is_null() || self.wizard.page != WizardPage::InstallFolder {
            return;
        }
        self.focus = Some(ControlId::EditPath);
        unsafe {
            SetFocus(self.edit_hwnd);
            SendMessageW(self.edit_hwnd, EM_SETSEL, 0, -1);
        }
        self.invalidate();
    }

    fn start_validation_worker(&mut self) {
        if self.validation_tx.is_some() || self.hwnd.is_null() {
            return;
        }
        let hwnd_raw = self.hwnd as usize;
        let (tx, rx) = mpsc::channel::<(u64, PathBuf)>();
        if thread::Builder::new()
            .name("wizard-folder-check".to_owned())
            .spawn(move || {
                while let Ok(mut job) = rx.recv() {
                    // Coalesce burst edits to only the latest pending path.
                    while let Ok(newer) = rx.try_recv() {
                        job = newer;
                    }
                    let (gen_id, dir) = job;
                    let inspection = inspect_folder_for_wizard(&dir);
                    let boxed = Box::into_raw(Box::new((gen_id, inspection)));
                    unsafe {
                        if PostMessageW(
                            hwnd_raw as HWND,
                            WM_APP_VALIDATION_DONE,
                            0,
                            boxed as LPARAM,
                        ) == 0
                        {
                            drop(Box::from_raw(boxed));
                            break;
                        }
                    }
                }
            })
            .is_ok()
        {
            self.validation_tx = Some(tx);
        }
    }

    fn start_detect_worker(&mut self) {
        if !self.detect_running || self.hwnd.is_null() {
            return;
        }
        let hwnd_raw = self.hwnd as usize;
        let _ = thread::Builder::new()
            .name("wizard-auto-detect".to_owned())
            .spawn(move || {
                let detected = auto_detect_install_dirs();
                let tags = compute_candidate_tags(&detected);
                let boxed = Box::into_raw(Box::new((detected, tags)));
                unsafe {
                    if PostMessageW(hwnd_raw as HWND, WM_APP_DETECT_DONE, 0, boxed as LPARAM) == 0 {
                        drop(Box::from_raw(boxed));
                    }
                }
            });
    }

    fn schedule_folder_validation(&mut self, dir: PathBuf, debounce: bool) {
        self.validation_gen = self.validation_gen.wrapping_add(1).max(1);
        if dir.as_os_str().is_empty() {
            self.pending_validate_dir = None;
            self.validation_pending = false;
            if !self.hwnd.is_null() {
                unsafe { KillTimer(self.hwnd, TIMER_VALIDATE_DEBOUNCE) };
            }
            self.wizard.apply_folder_inspection(FolderInspection {
                target_dir: PathBuf::new(),
                validation: FolderValidation::Invalid {
                    summary: americasm_installer::wizard::NO_FOLDER_SUMMARY.to_owned(),
                },
                mode: WizardMode::FreshInstall,
                auto_update_on_launch: None,
            });
            return;
        }
        self.wizard.target_dir = dir.clone();
        self.validation_pending = true;
        if debounce && !self.hwnd.is_null() {
            self.pending_validate_dir = Some(dir);
            unsafe {
                SetTimer(
                    self.hwnd,
                    TIMER_VALIDATE_DEBOUNCE,
                    VALIDATE_DEBOUNCE_MS,
                    None,
                );
            }
        } else {
            self.pending_validate_dir = None;
            if !self.hwnd.is_null() {
                unsafe { KillTimer(self.hwnd, TIMER_VALIDATE_DEBOUNCE) };
            }
            if let Some(tx) = &self.validation_tx {
                let _ = tx.send((self.validation_gen, dir));
            }
        }
    }

    fn flush_debounced_validation(&mut self) {
        if !self.hwnd.is_null() {
            unsafe { KillTimer(self.hwnd, TIMER_VALIDATE_DEBOUNCE) };
        }
        if let Some(dir) = self.pending_validate_dir.take()
            && let Some(tx) = &self.validation_tx
        {
            let _ = tx.send((self.validation_gen, dir));
        }
    }

    fn apply_validation_result(&mut self, gen_id: u64, inspection: FolderInspection) {
        if gen_id != self.validation_gen {
            return;
        }
        self.validation_pending = false;
        self.wizard.apply_folder_inspection(inspection);
        self.maybe_auto_prefill_detected();
        self.invalidate();
    }

    fn apply_detected_candidates(&mut self, candidates: Vec<PathBuf>, tags: Vec<String>) {
        self.detect_running = false;
        self.wizard.detected_candidates = candidates;
        self.candidate_tags = tags;
        self.maybe_auto_prefill_detected();
        self.invalidate();
    }

    /// Pre-fills the first detected valid host runner folder when the initial default path has no
    /// valid host (e.g. empty, missing, or pointing at raw game files) and the user hasn't
    /// explicitly passed `--target` or edited the folder input yet.
    fn maybe_auto_prefill_detected(&mut self) {
        if !self.auto_prefill_eligible
            || self.user_edited_path
            || self.validation_pending
            || self.detect_running
        {
            return;
        }
        let has_valid_host = matches!(
            self.wizard.validation,
            FolderValidation::Valid {
                has_larp_exe: true,
                ..
            }
        );
        if has_valid_host {
            self.auto_prefill_eligible = false;
            return;
        }
        if let Some(best) = self
            .wizard
            .detected_candidates
            .iter()
            .find(|p| !paths_equal_ignore_case(p, &self.wizard.target_dir))
            .cloned()
        {
            self.auto_prefill_eligible = false;
            self.schedule_folder_validation(best, false);
            self.sync_edit();
        }
    }

    fn after_page_change(&mut self) {
        self.focus = None;
        self.hovered = None;
        self.pressed = None;
        self.details_copied = false;
        self.sync_edit();
        self.invalidate();
    }

    fn trigger_worker(&mut self) {
        let hwnd_raw = self.hwnd as usize;
        let target_dir = self.wizard.target_dir.clone();
        let action = self.wizard.action;
        let options = self.wizard.options.clone();
        let pubkey_override = self.pubkey_override.clone();
        let force =
            self.force_install || matches!(action, WizardAction::Install | WizardAction::Repair);

        self.display_progress = 2.0;
        unsafe {
            SetTimer(self.hwnd, TIMER_SMOOTH_PROGRESS, 30, None);
        }

        thread::spawn(move || {
            let send = |ev: WizardWorkerEvent| {
                let boxed = Box::into_raw(Box::new(ev));
                unsafe {
                    let ok =
                        PostMessageW(hwnd_raw as HWND, WM_APP_WORKER_EVENT, 0, boxed as LPARAM);
                    if ok == 0 {
                        drop(Box::from_raw(boxed));
                    }
                }
            };

            if action == WizardAction::Uninstall {
                send(WizardWorkerEvent::Progress(
                    20,
                    "Removing AmericasM files...".to_owned(),
                ));
                match uninstall(&target_dir, options.purge_data_mp_on_uninstall) {
                    Ok(rep) if !rep.failed.is_empty() => {
                        // Files of ours are still there (in use): the Installed apps entry and
                        // the record stay, so Uninstall can be run again to finish.
                        let _ = program::remove_after_exit(&rep.pending_after_exit);
                        let list: Vec<String> =
                            rep.failed.iter().map(|p| p.display().to_string()).collect();
                        send(WizardWorkerEvent::Done(WizardOutcome::Failed {
                            message: format!(
                                "Uninstall could not remove {} file(s), probably because the game is still running. Close the game and run Uninstall again.\n{}",
                                list.len(),
                                list.join("\n")
                            ),
                        }));
                    }
                    Ok(rep) => {
                        send(WizardWorkerEvent::Progress(
                            70,
                            "Removing shortcuts and the Installed apps entry...".to_owned(),
                        ));
                        remove_user_shortcuts(&target_dir);
                        let _ = program::remove_registry_entries(&target_dir);
                        // The running AmericasM.exe goes once this window closes.
                        let _ = program::remove_after_exit(&rep.pending_after_exit);
                        let done = if rep.kept_modified.is_empty() {
                            "AmericasM was removed.".to_owned()
                        } else {
                            format!(
                                "AmericasM was removed. {} changed file(s) were kept.",
                                rep.kept_modified.len()
                            )
                        };
                        send(WizardWorkerEvent::Progress(100, done));
                        send(WizardWorkerEvent::Done(WizardOutcome::Uninstalled {
                            removed_asi: rep.removed_asi,
                            purged_data_mp: rep.removed_data_mp,
                        }));
                    }
                    Err(err) => {
                        send(WizardWorkerEvent::Done(WizardOutcome::Failed {
                            message: format!("Uninstall failed: {err}"),
                        }));
                    }
                }
                return;
            }

            // Install / Update / Repair
            let pubkey = match resolve_release_pubkey(pubkey_override.as_deref()) {
                Ok(pk) => pk,
                Err(err) => {
                    send(WizardWorkerEvent::Done(WizardOutcome::Failed {
                        message: format!("Invalid Ed25519 release public key: {err}"),
                    }));
                    return;
                }
            };

            if let Some(sf) = default_saved_path_file() {
                let _ = save_install_path(&sf, &target_dir);
            }

            let update_res = perform_signed_github_update_with_progress(
                &target_dir,
                &pubkey,
                None,
                force,
                |pct, msg| send(WizardWorkerEvent::Progress(pct, msg.to_owned())),
            );
            // A check that worked here (Verify & repair included) clears a run of failures; the
            // launch after Setup skips its own check.
            if let Some(path) = americasm_installer::update_health::update_check_path() {
                americasm_installer::update_health::note_update_outcome(
                    &path,
                    &update_res,
                    unix_now(),
                );
            }

            match update_res {
                Ok(maybe_report) => {
                    send(WizardWorkerEvent::Progress(
                        94,
                        "Saving your settings...".to_owned(),
                    ));
                    let _ = write_launcher_config(
                        &target_dir,
                        &LauncherConfig {
                            auto_update_on_launch: options.auto_update_on_launch,
                            series_s_mode: read_launcher_config(&target_dir)
                                .map(|c| c.series_s_mode)
                                .unwrap_or(false),
                        },
                    );
                    // AmericasM.exe in the game folder, files of earlier versions removed,
                    // the record of installed files, then the protocol and Installed apps entry.
                    let tidy = program::tidy_install(&target_dir, true);
                    if let Some(exe) = &tidy.program_exe {
                        program::register_program(&target_dir, exe);
                    }

                    send(WizardWorkerEvent::Progress(
                        97,
                        "Creating shortcuts...".to_owned(),
                    ));
                    let programs = known_start_menu_programs_dir();
                    let mut specs = build_shortcut_specs(
                        &target_dir,
                        &options,
                        known_desktop_dir().as_deref(),
                        programs.as_deref(),
                    );
                    // Install: the player picked this folder and ticked these shortcuts, so
                    // they start this install even if they started another AmericasM folder.
                    if action != WizardAction::Install {
                        // Update and Repair refresh the shortcuts this folder already has and
                        // bring back a missing Start menu entry (Windows Search needs it). They
                        // don't bring back a deleted Desktop shortcut or take over another
                        // install's.
                        specs.retain(|s| {
                            refresh_keeps_shortcut(s, &target_dir, programs.as_deref())
                        });
                    }
                    let created = specs
                        .iter()
                        .filter(|spec| create_windows_shortcut(spec).is_ok())
                        .count();

                    let outcome = match maybe_report {
                        Some(rep) => {
                            let short = rep.asi_blake3_hex.chars().take(16).collect();
                            send(WizardWorkerEvent::Progress(
                                100,
                                format!("AmericasM {} is ready.", rep.installed_version),
                            ));
                            WizardOutcome::Installed {
                                version: rep.installed_version,
                                blake3_short: short,
                                already_up_to_date: false,
                                shortcuts_created: created,
                            }
                        }
                        None => {
                            let outcome =
                                resolve_wizard_up_to_date_outcome(&target_dir, &pubkey, created);
                            if let WizardOutcome::Installed { ref version, .. } = outcome {
                                send(WizardWorkerEvent::Progress(
                                    100,
                                    format!("AmericasM {version} is ready."),
                                ));
                            }
                            outcome
                        }
                    };
                    send(WizardWorkerEvent::Done(outcome));
                }
                Err(err) => {
                    send(WizardWorkerEvent::Done(WizardOutcome::Failed {
                        message: format!("{err}"),
                    }));
                }
            }
        });
    }

    fn close(&self) {
        if !self.wizard.operation_running {
            unsafe { DestroyWindow(self.hwnd) };
        }
    }

    /// The main button of each page (also what Enter does).
    fn primary_action(&mut self) {
        match self.wizard.page {
            WizardPage::Welcome | WizardPage::Options => {
                if self.validation_pending {
                    return;
                }
                if self.wizard.start_now() {
                    self.after_page_change();
                    self.trigger_worker();
                } else if !self.wizard.operation_running {
                    self.wizard.open_folder_page();
                    self.after_page_change();
                    self.focus_edit();
                }
            }
            WizardPage::InstallFolder => {
                if self.validation_pending {
                    return;
                }
                if self.wizard.confirm_folder() {
                    self.after_page_change();
                }
            }
            WizardPage::Progress => {}
            WizardPage::Complete => match &self.wizard.outcome {
                Some(WizardOutcome::Installed { .. }) => {
                    // The launcher opens; the game starts when the player joins a server.
                    self.open_hub_after_close = true;
                    self.close();
                }
                Some(WizardOutcome::Failed { .. }) => {
                    if self.wizard.retry() {
                        self.after_page_change();
                        self.trigger_worker();
                    }
                }
                _ => self.close(),
            },
        }
    }

    fn escape(&mut self) {
        if self.wizard.operation_running {
            return;
        }
        if self.wizard.page == WizardPage::InstallFolder {
            if self.wizard.back() {
                self.after_page_change();
            }
        } else {
            self.close();
        }
    }

    fn handle_click(&mut self, id: ControlId) {
        match id {
            ControlId::BtnPrimary => self.primary_action(),
            ControlId::BtnClose => self.close(),
            ControlId::BtnBack => {
                if self.wizard.back() {
                    self.after_page_change();
                }
            }
            ControlId::BtnPlay => {
                self.open_hub_after_close = true;
                self.close();
            }
            ControlId::BtnChangeFolder => {
                self.wizard.open_folder_page();
                self.after_page_change();
                self.focus_edit();
            }
            ControlId::BtnBrowse => {
                let raw_path = self.wizard.target_dir.to_string_lossy();
                let init = (!raw_path.starts_with(r"\\") && self.wizard.target_dir.is_dir())
                    .then_some(self.wizard.target_dir.as_path());
                if let Some(chosen) = pick_folder_modern(self.hwnd, init) {
                    self.user_edited_path = true;
                    self.schedule_folder_validation(chosen, false);
                    self.sync_edit();
                    self.invalidate();
                }
            }
            ControlId::BtnManage => {
                self.wizard.return_to_manage();
                self.after_page_change();
            }
            ControlId::BtnCopyDetails => {
                if let Some(WizardOutcome::Failed { message }) = &self.wizard.outcome {
                    let text = format!(
                        "AmericasM Setup {}\nFolder: {}\n{}",
                        env!("CARGO_PKG_VERSION"),
                        self.wizard.target_dir.display(),
                        message
                    );
                    self.details_copied = copy_text_to_clipboard(self.hwnd, &text);
                    self.invalidate();
                }
            }
            ControlId::ActionUpdate => {
                self.wizard.select_action(WizardAction::Update);
                self.invalidate();
            }
            ControlId::ActionRepair => {
                self.wizard.select_action(WizardAction::Repair);
                self.invalidate();
            }
            ControlId::ActionUninstall => {
                self.wizard.select_action(WizardAction::Uninstall);
                self.invalidate();
            }
            ControlId::OptDesktop => {
                self.wizard.options.create_desktop_shortcut =
                    !self.wizard.options.create_desktop_shortcut;
                self.invalidate();
            }
            ControlId::OptStartMenu => {
                self.wizard.options.create_start_menu_shortcut =
                    !self.wizard.options.create_start_menu_shortcut;
                self.invalidate();
            }
            ControlId::OptAutoUpdate => {
                self.wizard.options.auto_update_on_launch =
                    !self.wizard.options.auto_update_on_launch;
                self.invalidate();
            }
            ControlId::OptPurgeDataMp => {
                self.wizard.options.purge_data_mp_on_uninstall =
                    !self.wizard.options.purge_data_mp_on_uninstall;
                self.invalidate();
            }
            ControlId::Candidate(idx) => {
                if let Some(path) = self.wizard.detected_candidates.get(idx).cloned() {
                    self.user_edited_path = true;
                    self.schedule_folder_validation(path, false);
                    self.sync_edit();
                    self.invalidate();
                }
            }
            ControlId::EditPath => self.focus_edit(),
        }
    }

    fn hit_test(&self, x: i32, y: i32) -> Option<ControlId> {
        self.hits
            .iter()
            .rev()
            .find(|h| pt_in_rect(&h.rect, x, y))
            .map(|h| h.id)
    }

    /// Tab / Shift+Tab through everything clickable on the page, in reading order.
    fn move_focus(&mut self, backwards: bool) {
        let mut order: Vec<ControlId> = Vec::new();
        for h in &self.hits {
            if !order.contains(&h.id) {
                order.push(h.id);
            }
        }
        if order.is_empty() {
            return;
        }
        let n = order.len();
        let next = match self.focus.and_then(|f| order.iter().position(|x| *x == f)) {
            Some(i) if backwards => (i + n - 1) % n,
            Some(i) => (i + 1) % n,
            None if backwards => n - 1,
            None => 0,
        };
        let id = order[next];
        self.focus_visible = true;
        if id == ControlId::EditPath {
            self.focus_edit();
        } else {
            self.focus = Some(id);
            unsafe {
                SetFocus(self.hwnd);
            }
        }
        self.invalidate();
    }

    fn is_focused(&self, id: ControlId) -> bool {
        self.focus_visible && self.focus == Some(id)
    }

    fn invalidate(&self) {
        unsafe {
            InvalidateRect(self.hwnd, null(), 0);
        }
    }

    unsafe fn button(
        &mut self,
        hdc: *mut core::ffi::c_void,
        id: ControlId,
        r: RECT,
        label: &str,
        kind: BtnKind,
        enabled: bool,
    ) {
        let st = BtnState {
            hovered: enabled && self.hovered == Some(id),
            pressed: enabled && self.pressed == Some(id),
            focused: enabled && self.is_focused(id),
            disabled: !enabled,
        };
        unsafe { paint_button(hdc, &self.fonts, self.dpi, &r, label, kind, st) };
        if enabled {
            self.hits.push(HitRegion { id, rect: r });
        }
    }

    /// Checkbox plus label; the whole row is clickable.
    unsafe fn check_row(
        &mut self,
        hdc: *mut core::ffi::c_void,
        id: ControlId,
        x: i32,
        y: i32,
        checked: bool,
        label: &str,
    ) {
        let row_h = self.s(28);
        let hovered = self.hovered == Some(id);
        unsafe {
            paint_checkbox(
                hdc,
                &self.fonts,
                self.dpi,
                x,
                y + row_h / 2,
                checked,
                hovered,
            );
            let tx = x + self.s(30);
            let tw = measure_text(hdc, self.fonts.body, label);
            draw_text(
                hdc,
                self.fonts.body,
                COL_TEXT_PRIMARY,
                label,
                mk_rect(tx, y, tw + self.s(4), row_h),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            let hit = mk_rect(x - self.s(6), y, tx - x + tw + self.s(14), row_h);
            if self.is_focused(id) {
                draw_frame(hdc, &hit, COL_ACCENT_BLUE, 1);
            }
            self.hits.push(HitRegion { id, rect: hit });
        }
    }

    fn paint(&mut self, hdc: *mut core::ffi::c_void, client: RECT) {
        self.hits.clear();
        let w = client.right - client.left;
        let h = client.bottom - client.top;
        let header_h = self.s(WIZARD_HEADER_H);
        let footer_h = self.s(WIZARD_FOOTER_H);
        let content_bottom = h - footer_h;

        unsafe {
            fill_solid(hdc, &client, COL_BG_CANVAS);

            // Header: brand, version, steps
            fill_solid(hdc, &mk_rect(0, 0, w, header_h), COL_BG_TOPBAR);
            fill_solid(hdc, &mk_rect(0, 0, w, self.s(2)), COL_BRAND_GREEN);
            draw_hline(hdc, 0, w, header_h - 1, COL_BORDER);
            let pad = self.s(WIZARD_PAD);
            draw_brand_mark(hdc, self.icon_small, pad, self.s(18), self.s(28));
            draw_text(
                hdc,
                self.fonts.section,
                COL_TEXT_PRIMARY,
                "AmericasM Setup",
                mk_rect(pad + self.s(40), self.s(13), self.s(220), self.s(22)),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            draw_text(
                hdc,
                self.fonts.small,
                COL_TEXT_MUTED,
                &format!("Version {}", env!("CARGO_PKG_VERSION")),
                mk_rect(pad + self.s(40), self.s(34), self.s(220), self.s(18)),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            self.paint_steps(hdc, w, header_h);

            match self.wizard.page {
                WizardPage::Welcome | WizardPage::Options => {
                    self.paint_welcome(hdc, w, header_h);
                }
                WizardPage::InstallFolder => self.paint_folder(hdc, w, header_h, content_bottom),
                WizardPage::Progress => self.paint_progress(hdc, w, header_h, content_bottom),
                WizardPage::Complete => self.paint_complete(hdc, w, header_h, content_bottom),
            }

            fill_solid(hdc, &mk_rect(0, content_bottom, w, footer_h), COL_BG_TOPBAR);
            draw_hline(hdc, 0, w, content_bottom, COL_BORDER);
            self.paint_footer(hdc, w, content_bottom, footer_h);
        }
    }

    unsafe fn paint_steps(&mut self, hdc: *mut core::ffi::c_void, w: i32, header_h: i32) {
        let labels: [&str; 3] = if self.wizard.action.is_uninstall() {
            ["Choose", "Remove", "Done"]
        } else {
            ["Set up", "Install", "Play"]
        };
        let (current, failed) = match self.wizard.page {
            WizardPage::Welcome | WizardPage::InstallFolder | WizardPage::Options => {
                (0usize, false)
            }
            WizardPage::Progress => (1, false),
            WizardPage::Complete => match self.wizard.outcome {
                Some(WizardOutcome::Failed { .. }) => (1, true),
                _ => (3, false),
            },
        };
        let tile = self.s(20);
        let gap = self.s(8);
        let conn = self.s(16);
        let conn_margin = self.s(8);
        let widths: Vec<i32> = labels
            .iter()
            .map(|l| unsafe { measure_text(hdc, self.fonts.small, l) })
            .collect();
        let total: i32 = widths.iter().map(|lw| tile + gap + lw).sum::<i32>()
            + (labels.len() as i32 - 1) * (conn + conn_margin * 2);
        let mut x = w - self.s(WIZARD_PAD) - total;
        let cy = header_h / 2;
        for (i, label) in labels.iter().enumerate() {
            let r = mk_rect(x, cy - tile / 2, tile, tile);
            let done = i < current;
            let is_cur = i == current;
            let center = DT_CENTER | DT_VCENTER | DT_SINGLELINE;
            unsafe {
                if done {
                    draw_flat_box(hdc, &r, COL_STATUS_OK, COL_STATUS_OK);
                    draw_text(
                        hdc,
                        self.fonts.icon_small,
                        COL_BG_INSET,
                        ICON_CHECK,
                        r,
                        center,
                    );
                } else if is_cur && failed {
                    draw_flat_box(hdc, &r, COL_STATUS_DANGER, COL_STATUS_DANGER);
                    draw_text(hdc, self.fonts.body_bold, COL_BG_INSET, "!", r, center);
                } else if is_cur {
                    draw_flat_box(hdc, &r, COL_ACCENT_BLUE, COL_ACCENT_BLUE);
                    draw_text(
                        hdc,
                        self.fonts.body_bold,
                        COL_BG_INSET,
                        &(i + 1).to_string(),
                        r,
                        center,
                    );
                } else {
                    draw_flat_box(hdc, &r, COL_BG_INSET, COL_BORDER);
                    draw_text(
                        hdc,
                        self.fonts.small,
                        COL_TEXT_MUTED,
                        &(i + 1).to_string(),
                        r,
                        center,
                    );
                }
                let label_col = if is_cur {
                    COL_TEXT_PRIMARY
                } else if done {
                    COL_TEXT_SECONDARY
                } else {
                    COL_TEXT_MUTED
                };
                draw_text(
                    hdc,
                    self.fonts.small,
                    label_col,
                    label,
                    mk_rect(x + tile + gap, cy - self.s(10), widths[i] + 2, self.s(20)),
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
            }
            x += tile + gap + widths[i];
            if i + 1 < labels.len() {
                let col = if done { COL_STATUS_OK } else { COL_BORDER };
                unsafe { draw_hline(hdc, x + conn_margin, x + conn_margin + conn, cy, col) };
                x += conn + conn_margin * 2;
            }
        }
    }

    unsafe fn paint_title(
        &self,
        hdc: *mut core::ffi::c_void,
        x: i32,
        top: i32,
        width: i32,
        title: &str,
        subtitle: &str,
    ) {
        unsafe {
            draw_text(
                hdc,
                self.fonts.title,
                COL_TEXT_PRIMARY,
                title,
                mk_rect(x, top + self.s(22), width, self.s(32)),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
            draw_text(
                hdc,
                self.fonts.body,
                COL_TEXT_SECONDARY,
                subtitle,
                mk_rect(x, top + self.s(56), width, self.s(20)),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
        }
    }

    unsafe fn paint_folder_card(&mut self, hdc: *mut core::ffi::c_void, r: RECT) {
        let dpi = self.dpi;
        unsafe {
            draw_flat_box(hdc, &r, COL_BG_SURFACE, COL_BORDER);
            let inner_l = r.left + self.s(16);
            let label = "Change…";
            let btn_w = button_width(hdc, &self.fonts, label, BtnKind::Secondary, dpi);
            let btn_h = self.s(34);
            let btn_r = mk_rect(
                r.right - self.s(16) - btn_w,
                r.top + (r.bottom - r.top - btn_h) / 2,
                btn_w,
                btn_h,
            );
            let text_w = btn_r.left - self.s(16) - inner_l;
            draw_text(
                hdc,
                self.fonts.micro,
                COL_TEXT_MUTED,
                americasm_installer::wizard::LAUNCHER_FOLDER_LABEL,
                mk_rect(inner_l, r.top + self.s(12), text_w, self.s(14)),
                DT_LEFT | DT_SINGLELINE,
            );
            let path = self.wizard.target_dir.to_string_lossy().into_owned();
            let path_r = mk_rect(inner_l, r.top + self.s(29), text_w, self.s(22));
            if path.is_empty() {
                draw_text(
                    hdc,
                    self.fonts.body,
                    COL_TEXT_SECONDARY,
                    "No launcher folder found yet",
                    path_r,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
            } else {
                draw_text(
                    hdc,
                    self.fonts.mono,
                    COL_TEXT_PRIMARY,
                    &path,
                    path_r,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_PATH_ELLIPSIS,
                );
            }
            let line_y = r.top + self.s(54);
            let dot = self.s(8);
            let (status_col, status_txt) = if self.validation_pending {
                (COL_ACCENT_BLUE, "Checking folder…")
            } else {
                (
                    validation_color(&self.wizard.validation),
                    self.wizard.validation.summary(),
                )
            };
            fill_solid(
                hdc,
                &mk_rect(inner_l, line_y + (self.s(18) - dot) / 2, dot, dot),
                status_col,
            );
            draw_text(
                hdc,
                self.fonts.small,
                COL_TEXT_SECONDARY,
                status_txt,
                mk_rect(
                    inner_l + self.s(16),
                    line_y,
                    text_w - self.s(16),
                    self.s(18),
                ),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
            self.button(
                hdc,
                ControlId::BtnChangeFolder,
                btn_r,
                label,
                BtnKind::Secondary,
                true,
            );
        }
    }

    unsafe fn paint_welcome(&mut self, hdc: *mut core::ffi::c_void, w: i32, top: i32) {
        let dpi = self.dpi;
        let pad = self.s(WIZARD_PAD);
        let cw = w - pad * 2;
        let existing = matches!(self.wizard.mode, WizardMode::ExistingInstall { .. });

        let title = match &self.wizard.mode {
            WizardMode::ExistingInstall {
                installed_version: Some(v),
                ..
            } => format!("AmericasM {v} is installed"),
            WizardMode::ExistingInstall { .. } => "AmericasM is installed".to_owned(),
            WizardMode::FreshInstall => "Install AmericasM".to_owned(),
        };
        let subtitle = if existing {
            "Update to the newest version, repair a broken install, or remove it."
        } else {
            "Choose your launcher folder and options, then press Install."
        };

        unsafe {
            self.paint_title(hdc, pad, top, cw, &title, subtitle);
            self.paint_folder_card(hdc, mk_rect(pad, top + self.s(92), cw, self.s(80)));

            let sec_y = top + self.s(194);
            if existing {
                draw_text(
                    hdc,
                    self.fonts.micro,
                    COL_TEXT_MUTED,
                    "Manage installation",
                    mk_rect(pad, sec_y, cw, self.s(14)),
                    DT_LEFT | DT_SINGLELINE,
                );
                let gap = self.s(12);
                let tile_w = (cw - gap * 2) / 3;
                let tile_y = sec_y + self.s(22);
                let tile_h = self.s(78);
                let tiles = [
                    (
                        ControlId::ActionUpdate,
                        WizardAction::Update,
                        "Update",
                        "Get the newest version.",
                    ),
                    (
                        ControlId::ActionRepair,
                        WizardAction::Repair,
                        "Repair",
                        "Download and replace every AmericasM file.",
                    ),
                    (
                        ControlId::ActionUninstall,
                        WizardAction::Uninstall,
                        "Uninstall",
                        "Remove AmericasM from this launcher folder.",
                    ),
                ];
                for (i, (id, act, name, desc)) in tiles.iter().enumerate() {
                    let r = mk_rect(pad + (i as i32) * (tile_w + gap), tile_y, tile_w, tile_h);
                    let selected = self.wizard.action == *act;
                    let hovered = self.hovered == Some(*id);
                    let accent = if *act == WizardAction::Uninstall {
                        COL_STATUS_DANGER
                    } else {
                        COL_ACCENT_BLUE
                    };
                    let fill = if selected || hovered {
                        COL_BG_SURFACE_HOVER
                    } else {
                        COL_BG_SURFACE
                    };
                    let border = if selected {
                        accent
                    } else if hovered {
                        COL_TEXT_MUTED
                    } else {
                        COL_BORDER
                    };
                    draw_flat_box(hdc, &r, fill, border);
                    if selected {
                        draw_frame(hdc, &inflate(&r, -1), accent, 1);
                    }
                    paint_radio(
                        hdc,
                        dpi,
                        r.left + self.s(14),
                        r.top + self.s(22),
                        selected,
                        accent,
                        hovered,
                    );
                    draw_text(
                        hdc,
                        self.fonts.body_bold,
                        COL_TEXT_PRIMARY,
                        name,
                        mk_rect(
                            r.left + self.s(38),
                            r.top + self.s(12),
                            tile_w - self.s(50),
                            self.s(20),
                        ),
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                    );
                    draw_text(
                        hdc,
                        self.fonts.small,
                        COL_TEXT_SECONDARY,
                        desc,
                        mk_rect(
                            r.left + self.s(14),
                            r.top + self.s(38),
                            tile_w - self.s(28),
                            self.s(34),
                        ),
                        DT_LEFT | DT_WORDBREAK,
                    );
                    if self.is_focused(*id) {
                        draw_frame(hdc, &inflate(&r, self.s(3)), COL_ACCENT_BLUE, 1);
                    }
                    self.hits.push(HitRegion { id: *id, rect: r });
                }
                let opt_y = tile_y + tile_h + self.s(18);
                if self.wizard.action.is_uninstall() {
                    self.check_row(
                        hdc,
                        ControlId::OptPurgeDataMp,
                        pad,
                        opt_y,
                        self.wizard.options.purge_data_mp_on_uninstall,
                        "Also delete multiplayer settings and saved servers",
                    );
                } else {
                    self.check_row(
                        hdc,
                        ControlId::OptAutoUpdate,
                        pad,
                        opt_y,
                        self.wizard.options.auto_update_on_launch,
                        "Keep AmericasM up to date automatically",
                    );
                }
            } else {
                draw_text(
                    hdc,
                    self.fonts.micro,
                    COL_TEXT_MUTED,
                    "Installation options",
                    mk_rect(pad, sec_y, cw, self.s(14)),
                    DT_LEFT | DT_SINGLELINE,
                );
                let art = mk_rect(w - pad - self.s(278), sec_y, self.s(278), self.s(124));
                if !cover::draw(hdc, art) {
                    draw_brand_mark(
                        hdc,
                        self.icon_small,
                        art.left + self.s(91),
                        art.top + self.s(14),
                        self.s(96),
                    );
                }
                let rows = [
                    (
                        ControlId::OptDesktop,
                        self.wizard.options.create_desktop_shortcut,
                        "Create a desktop shortcut",
                    ),
                    (
                        ControlId::OptStartMenu,
                        self.wizard.options.create_start_menu_shortcut,
                        "Add to the Start menu",
                    ),
                    (
                        ControlId::OptAutoUpdate,
                        self.wizard.options.auto_update_on_launch,
                        "Keep AmericasM up to date automatically",
                    ),
                ];
                for (i, (id, checked, label)) in rows.iter().enumerate() {
                    let y = sec_y + self.s(22) + (i as i32) * self.s(34);
                    self.check_row(hdc, *id, pad, y, *checked, label);
                }
            }
        }
    }

    unsafe fn paint_folder(&mut self, hdc: *mut core::ffi::c_void, w: i32, top: i32, bottom: i32) {
        let pad = self.s(WIZARD_PAD);
        let cw = w - pad * 2;
        unsafe {
            self.paint_title(
                hdc,
                pad,
                top,
                cw,
                "Choose your launcher folder",
                americasm_installer::wizard::LAUNCHER_FOLDER_HINT,
            );

            let f = self.edit_frame_rect(w);
            let edit_focused = !self.edit_hwnd.is_null() && GetFocus() == self.edit_hwnd;
            let frame_border = if edit_focused {
                COL_ACCENT_BLUE
            } else if self.hovered == Some(ControlId::EditPath) {
                COL_TEXT_MUTED
            } else {
                COL_BORDER
            };
            draw_flat_box(hdc, &f, COL_BG_INSET, frame_border);
            // The live window shows the path in its edit control on top of this frame; the
            // offscreen test captures have no child window, so they draw the path here instead.
            #[cfg(test)]
            if self.edit_hwnd.is_null() {
                draw_text(
                    hdc,
                    self.fonts.mono,
                    COL_TEXT_PRIMARY,
                    &self.wizard.target_dir.to_string_lossy(),
                    mk_rect(
                        f.left + self.s(12),
                        f.top,
                        f.right - f.left - self.s(22),
                        f.bottom - f.top,
                    ),
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
            }
            self.hits.push(HitRegion {
                id: ControlId::EditPath,
                rect: f,
            });
            let browse_r = mk_rect(f.right + self.s(10), f.top, self.s(116), f.bottom - f.top);
            self.button(
                hdc,
                ControlId::BtnBrowse,
                browse_r,
                "Browse…",
                BtnKind::Secondary,
                true,
            );

            let val_y = f.bottom + self.s(14);
            let dot = self.s(8);
            let (val_col, val_txt) = if self.validation_pending {
                (COL_ACCENT_BLUE, "Checking folder…")
            } else {
                (
                    validation_color(&self.wizard.validation),
                    self.wizard.validation.summary(),
                )
            };
            fill_solid(
                hdc,
                &mk_rect(pad, val_y + (self.s(20) - dot) / 2, dot, dot),
                val_col,
            );
            draw_text(
                hdc,
                self.fonts.body,
                COL_TEXT_PRIMARY,
                val_txt,
                mk_rect(pad + self.s(16), val_y, cw - self.s(16), self.s(40)),
                DT_LEFT | DT_WORDBREAK,
            );

            let label_y = top + self.s(196);
            draw_text(
                hdc,
                self.fonts.micro,
                COL_TEXT_MUTED,
                "FOUND ON THIS PC",
                mk_rect(pad, label_y, cw, self.s(14)),
                DT_LEFT | DT_SINGLELINE,
            );
            let rows_top = label_y + self.s(22);
            if self.wizard.detected_candidates.is_empty() {
                let empty_msg = if self.detect_running {
                    "Scanning this PC for your launcher folder…"
                } else {
                    "Setup didn't find a launcher on this PC. Use Browse… to pick the folder."
                };
                draw_text(
                    hdc,
                    self.fonts.small,
                    COL_TEXT_SECONDARY,
                    empty_msg,
                    mk_rect(pad, rows_top, cw, self.s(20)),
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
                return;
            }
            let row_h = self.s(36);
            let step = self.s(42);
            let max_rows =
                (((bottom - self.s(10)) - rows_top + (step - row_h)) / step).max(1) as usize;
            let candidates = self.wizard.detected_candidates.clone();
            for (i, cand) in candidates.iter().take(max_rows).enumerate() {
                let id = ControlId::Candidate(i);
                let r = mk_rect(pad, rows_top + (i as i32) * step, cw, row_h);
                let selected = paths_equal_ignore_case(cand, &self.wizard.target_dir);
                let hovered = self.hovered == Some(id);
                let fill = if selected || hovered {
                    COL_BG_SURFACE_HOVER
                } else {
                    COL_BG_SURFACE
                };
                let border = if selected {
                    COL_ACCENT_BLUE
                } else if hovered {
                    COL_TEXT_MUTED
                } else {
                    COL_BORDER_SUBTLE
                };
                draw_flat_box(hdc, &r, fill, border);
                let cy = r.top + row_h / 2;
                paint_radio(
                    hdc,
                    self.dpi,
                    r.left + self.s(14),
                    cy,
                    selected,
                    COL_ACCENT_BLUE,
                    hovered,
                );
                let tag = self.candidate_tags.get(i).map(String::as_str).unwrap_or("");
                let tag_col = if tag.contains("Installed") || tag.contains("installed") {
                    COL_STATUS_OK
                } else if !tag.is_empty() && !tag.starts_with("Possible") {
                    COL_ACCENT_BLUE
                } else {
                    COL_TEXT_MUTED
                };
                let tag_w = measure_text(hdc, self.fonts.small, tag);
                draw_text(
                    hdc,
                    self.fonts.small,
                    tag_col,
                    tag,
                    mk_rect(r.right - self.s(14) - tag_w, r.top, tag_w + 2, row_h),
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
                let text_l = r.left + self.s(40);
                draw_text(
                    hdc,
                    self.fonts.mono,
                    if selected {
                        COL_TEXT_PRIMARY
                    } else {
                        COL_TEXT_SECONDARY
                    },
                    &cand.to_string_lossy(),
                    mk_rect(text_l, r.top, r.right - self.s(28) - tag_w - text_l, row_h),
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_PATH_ELLIPSIS,
                );
                if self.is_focused(id) {
                    draw_frame(hdc, &inflate(&r, self.s(3)), COL_ACCENT_BLUE, 1);
                }
                self.hits.push(HitRegion { id, rect: r });
            }
        }
    }

    unsafe fn paint_progress(
        &mut self,
        hdc: *mut core::ffi::c_void,
        w: i32,
        top: i32,
        bottom: i32,
    ) {
        let pad = self.s(WIZARD_PAD);
        let cw = w - pad * 2;
        let pct = self.display_progress.round().clamp(0.0, 100.0) as i32;
        unsafe {
            draw_text(
                hdc,
                self.fonts.title,
                COL_TEXT_PRIMARY,
                self.wizard.action.progress_heading(),
                mk_rect(pad, top + self.s(22), cw - self.s(90), self.s(32)),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            draw_text(
                hdc,
                self.fonts.section,
                COL_ACCENT_BLUE,
                &format!("{pct}%"),
                mk_rect(
                    w - pad - self.s(90),
                    top + self.s(22),
                    self.s(90),
                    self.s(32),
                ),
                DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
            );
            draw_text(
                hdc,
                self.fonts.body,
                COL_TEXT_SECONDARY,
                &self.wizard.status_headline,
                mk_rect(pad, top + self.s(56), cw, self.s(20)),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );

            let bar = mk_rect(pad, top + self.s(92), cw, self.s(8));
            draw_flat_box(hdc, &bar, COL_BG_INSET, COL_BORDER);
            let fill_w = ((cw - 2) * pct) / 100;
            if fill_w > 0 {
                fill_solid(
                    hdc,
                    &mk_rect(bar.left + 1, bar.top + 1, fill_w, bar.bottom - bar.top - 2),
                    COL_ACCENT_BLUE,
                );
            }

            // What has happened so far: finished steps get a check, the current one a dot.
            let mut steps: Vec<&str> = Vec::new();
            for line in &self.wizard.log_lines {
                if steps.last() != Some(&line.as_str()) {
                    steps.push(line.as_str());
                }
            }
            let list_top = top + self.s(124);
            let row_h = self.s(28);
            let max_rows = ((bottom - self.s(10) - list_top) / row_h).max(1) as usize;
            let start = steps.len().saturating_sub(max_rows);
            let running = self.wizard.operation_running;
            for (i, line) in steps[start..].iter().enumerate() {
                let y = list_top + (i as i32) * row_h;
                let is_current = running && start + i + 1 == steps.len();
                let icon_r = mk_rect(pad, y, self.s(20), row_h);
                if is_current {
                    let d = self.s(8);
                    fill_solid(
                        hdc,
                        &mk_rect(
                            icon_r.left + (self.s(20) - d) / 2,
                            y + (row_h - d) / 2,
                            d,
                            d,
                        ),
                        COL_ACCENT_BLUE,
                    );
                } else {
                    draw_text(
                        hdc,
                        self.fonts.icon_small,
                        COL_STATUS_OK,
                        ICON_CHECK,
                        icon_r,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                    );
                }
                draw_text(
                    hdc,
                    self.fonts.body,
                    if is_current {
                        COL_TEXT_PRIMARY
                    } else {
                        COL_TEXT_SECONDARY
                    },
                    line,
                    mk_rect(pad + self.s(30), y, cw - self.s(30), row_h),
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
            }
        }
    }

    unsafe fn paint_detail_rows(
        &self,
        hdc: *mut core::ffi::c_void,
        x: i32,
        y: i32,
        width: i32,
        rows: &[(&str, String, COLORREF)],
    ) {
        let row_h = self.s(30);
        let pad_v = self.s(8);
        let card = mk_rect(x, y, width, pad_v * 2 + row_h * rows.len() as i32);
        unsafe {
            draw_flat_box(hdc, &card, COL_BG_SURFACE, COL_BORDER);
            for (i, (label, value, col)) in rows.iter().enumerate() {
                let ry = y + pad_v + (i as i32) * row_h;
                if i > 0 {
                    draw_hline(
                        hdc,
                        x + self.s(16),
                        x + width - self.s(16),
                        ry,
                        COL_BORDER_SUBTLE,
                    );
                }
                draw_text(
                    hdc,
                    self.fonts.body,
                    COL_TEXT_MUTED,
                    label,
                    mk_rect(x + self.s(16), ry, self.s(150), row_h),
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
                draw_text(
                    hdc,
                    self.fonts.body,
                    *col,
                    value,
                    mk_rect(x + self.s(170), ry, width - self.s(186), row_h),
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_PATH_ELLIPSIS,
                );
            }
        }
    }

    unsafe fn paint_complete(
        &mut self,
        hdc: *mut core::ffi::c_void,
        w: i32,
        top: i32,
        bottom: i32,
    ) {
        let pad = self.s(WIZARD_PAD);
        let cw = w - pad * 2;
        let text_x = pad + self.s(60);
        let text_w = w - pad - text_x;
        let icon_r = mk_rect(pad, top + self.s(24), self.s(44), self.s(44));
        let center = DT_CENTER | DT_VCENTER | DT_SINGLELINE;
        let outcome = self.wizard.outcome.clone();
        unsafe {
            match outcome {
                Some(WizardOutcome::Installed {
                    version,
                    already_up_to_date,
                    ..
                }) => {
                    draw_text(
                        hdc,
                        self.fonts.icon_large,
                        COL_STATUS_OK,
                        ICON_COMPLETED,
                        icon_r,
                        center,
                    );
                    let title = if already_up_to_date {
                        "AmericasM is up to date"
                    } else {
                        match self.wizard.action {
                            WizardAction::Update => "AmericasM was updated",
                            WizardAction::Repair => "AmericasM was repaired",
                            _ => "AmericasM is installed",
                        }
                    };
                    let subtitle = if desktop_shortcut_exists(&self.wizard.target_dir) {
                        "Start it with Play, or with the Play AmericasM shortcut."
                    } else {
                        "Start it with Play."
                    };
                    self.paint_title(hdc, text_x, top, text_w, title, subtitle);
                    let rows = [
                        ("Version", version, COL_TEXT_PRIMARY),
                        (
                            americasm_installer::wizard::LAUNCHER_FOLDER_LABEL,
                            self.wizard.target_dir.to_string_lossy().into_owned(),
                            COL_TEXT_PRIMARY,
                        ),
                        ("Shortcuts", self.shortcut_summary.clone(), COL_TEXT_PRIMARY),
                        (
                            "Updates",
                            if self.wizard.options.auto_update_on_launch {
                                "Automatic, checked each time you play".to_owned()
                            } else {
                                "Manual, run Setup to update".to_owned()
                            },
                            COL_TEXT_PRIMARY,
                        ),
                        ("Singleplayer saves", "Untouched".to_owned(), COL_STATUS_OK),
                    ];
                    self.paint_detail_rows(hdc, pad, top + self.s(100), cw, &rows);
                }
                Some(WizardOutcome::Uninstalled {
                    removed_asi,
                    purged_data_mp,
                }) => {
                    draw_text(
                        hdc,
                        self.fonts.icon_large,
                        COL_STATUS_OK,
                        ICON_COMPLETED,
                        icon_r,
                        center,
                    );
                    self.paint_title(
                        hdc,
                        text_x,
                        top,
                        text_w,
                        "AmericasM was removed",
                        "Your game and singleplayer saves were not changed.",
                    );
                    let rows = [
                        (
                            "AmericasM files",
                            if removed_asi {
                                "Removed"
                            } else {
                                "Already gone"
                            }
                            .to_owned(),
                            COL_TEXT_PRIMARY,
                        ),
                        (
                            "Multiplayer settings",
                            if purged_data_mp {
                                "Deleted"
                            } else {
                                "Kept in the data-mp folder"
                            }
                            .to_owned(),
                            COL_TEXT_PRIMARY,
                        ),
                        ("Shortcuts", "Removed".to_owned(), COL_TEXT_PRIMARY),
                        ("Singleplayer saves", "Untouched".to_owned(), COL_STATUS_OK),
                    ];
                    self.paint_detail_rows(hdc, pad, top + self.s(100), cw, &rows);
                }
                Some(WizardOutcome::Failed { message }) => {
                    let fe = friendly_error(&message);
                    draw_text(
                        hdc,
                        self.fonts.icon_large,
                        COL_STATUS_DANGER,
                        ICON_ERROR,
                        icon_r,
                        center,
                    );
                    draw_text(
                        hdc,
                        self.fonts.title,
                        COL_TEXT_PRIMARY,
                        fe.title,
                        mk_rect(text_x, top + self.s(22), text_w, self.s(32)),
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                    );
                    draw_text(
                        hdc,
                        self.fonts.body,
                        COL_TEXT_SECONDARY,
                        fe.hint,
                        mk_rect(text_x, top + self.s(56), text_w, self.s(40)),
                        DT_LEFT | DT_WORDBREAK,
                    );

                    let box_top = top + self.s(112);
                    let box_h = (bottom - self.s(18) - box_top).min(self.s(200));
                    let details = mk_rect(pad, box_top, cw, box_h);
                    draw_flat_box(hdc, &details, COL_BG_INSET, COL_BORDER);
                    draw_text(
                        hdc,
                        self.fonts.micro,
                        COL_TEXT_MUTED,
                        "DETAILS",
                        mk_rect(
                            details.left + self.s(14),
                            details.top + self.s(12),
                            self.s(120),
                            self.s(14),
                        ),
                        DT_LEFT | DT_SINGLELINE,
                    );
                    let copy_label = if self.details_copied {
                        "Copied"
                    } else {
                        "Copy details"
                    };
                    let bw = button_width(hdc, &self.fonts, copy_label, BtnKind::Ghost, self.dpi);
                    let copy_r = mk_rect(
                        details.right - self.s(8) - bw,
                        details.top + self.s(6),
                        bw,
                        self.s(28),
                    );
                    self.button(
                        hdc,
                        ControlId::BtnCopyDetails,
                        copy_r,
                        copy_label,
                        BtnKind::Ghost,
                        true,
                    );
                    draw_text(
                        hdc,
                        self.fonts.mono,
                        COL_TEXT_SECONDARY,
                        &message,
                        mk_rect(
                            details.left + self.s(14),
                            details.top + self.s(40),
                            cw - self.s(28),
                            box_h - self.s(50),
                        ),
                        DT_LEFT | DT_WORDBREAK | DT_EDITCONTROL | DT_END_ELLIPSIS,
                    );
                }
                None => {}
            }
        }
    }

    unsafe fn paint_footer(
        &mut self,
        hdc: *mut core::ffi::c_void,
        w: i32,
        foot_top: i32,
        foot_h: i32,
    ) {
        let can = !self.validation_pending && self.wizard.validation.can_proceed();
        let existing = matches!(self.wizard.mode, WizardMode::ExistingInstall { .. });
        let needs_attention = matches!(
            self.wizard.validation,
            FolderValidation::NeedsAttention { .. }
        );
        let mut manage_link = false;
        let (buttons, note): (Vec<(ControlId, &str, BtnKind, bool)>, &str) = match self.wizard.page
        {
            WizardPage::Welcome | WizardPage::Options => {
                let primary = if self.validation_pending {
                    (ControlId::BtnPrimary, "Checking…", BtnKind::Secondary, false)
                } else if !can {
                    (
                        ControlId::BtnPrimary,
                        "Choose folder…",
                        BtnKind::Primary,
                        true,
                    )
                } else if existing {
                    let kind = if self.wizard.action.is_uninstall() {
                        BtnKind::Danger
                    } else {
                        BtnKind::Primary
                    };
                    (
                        ControlId::BtnPrimary,
                        self.wizard.action.primary_verb(),
                        kind,
                        true,
                    )
                } else if needs_attention {
                    (
                        ControlId::BtnPrimary,
                        "Install anyway",
                        BtnKind::Primary,
                        true,
                    )
                } else {
                    (ControlId::BtnPrimary, "Install", BtnKind::Primary, true)
                };
                if existing {
                    (
                        vec![
                            primary,
                            (ControlId::BtnPlay, "Play", BtnKind::Secondary, true),
                            (ControlId::BtnClose, "Close", BtnKind::Secondary, true),
                        ],
                        "",
                    )
                } else {
                    (
                        vec![
                            primary,
                            (ControlId::BtnClose, "Cancel", BtnKind::Secondary, true),
                        ],
                        "Takes about a minute. Needs an internet connection.",
                    )
                }
            }
            WizardPage::InstallFolder => (
                vec![
                    (
                        ControlId::BtnPrimary,
                        "Use this folder",
                        BtnKind::Primary,
                        can,
                    ),
                    (ControlId::BtnBack, "Back", BtnKind::Secondary, true),
                ],
                "",
            ),
            WizardPage::Progress => (
                vec![(ControlId::BtnPrimary, "Working…", BtnKind::Secondary, false)],
                "Please keep this window open.",
            ),
            WizardPage::Complete => match self.wizard.outcome {
                Some(WizardOutcome::Installed { .. }) => {
                    manage_link = true;
                    (
                        vec![
                            (ControlId::BtnPrimary, "Play now", BtnKind::Primary, true),
                            (ControlId::BtnClose, "Close", BtnKind::Secondary, true),
                        ],
                        "",
                    )
                }
                Some(WizardOutcome::Failed { .. }) => (
                    vec![
                        (ControlId::BtnPrimary, "Try again", BtnKind::Primary, can),
                        (
                            ControlId::BtnChangeFolder,
                            "Change folder",
                            BtnKind::Secondary,
                            true,
                        ),
                        (ControlId::BtnClose, "Close", BtnKind::Secondary, true),
                    ],
                    "Your singleplayer saves were not changed.",
                ),
                _ => (
                    vec![(ControlId::BtnPrimary, "Close", BtnKind::Primary, true)],
                    "",
                ),
            },
        };

        let btn_h = self.s(36);
        let by = foot_top + (foot_h - btn_h) / 2;
        let mut right = w - self.s(WIZARD_PAD);
        unsafe {
            for (id, label, kind, enabled) in &buttons {
                let bw = button_width(hdc, &self.fonts, label, *kind, self.dpi);
                let r = mk_rect(right - bw, by, bw, btn_h);
                self.button(hdc, *id, r, label, *kind, *enabled);
                right -= bw + self.s(10);
            }
            let pad = self.s(WIZARD_PAD);
            if manage_link {
                let label = "Repair or uninstall";
                let bw = button_width(hdc, &self.fonts, label, BtnKind::Ghost, self.dpi);
                self.button(
                    hdc,
                    ControlId::BtnManage,
                    mk_rect(pad - self.s(12), by, bw, btn_h),
                    label,
                    BtnKind::Ghost,
                    true,
                );
            } else if !note.is_empty() {
                draw_text(
                    hdc,
                    self.fonts.small,
                    COL_TEXT_MUTED,
                    note,
                    mk_rect(pad, foot_top, (right - pad).max(0), foot_h),
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
            }
        }
    }
}

fn compute_candidate_tags(candidates: &[PathBuf]) -> Vec<String> {
    candidates
        .iter()
        .map(|p| {
            let installed = inspect_install(p, None)
                .map(|s| s.installed)
                .unwrap_or(false);
            let runner = americasm_installer::host::detect_host(p)
                .map(|h| host_display_name(&h.name));
            match (runner, installed) {
                (Some(name), true) => format!("{name} · Installed"),
                (Some(name), false) => name,
                (None, true) => "AmericasM installed".to_owned(),
                (None, false) => "Possible host".to_owned(),
            }
        })
        .collect()
}

/// Opens Setup: one click installs into the detected game folder; an existing install offers
/// Update, Repair and Uninstall.
pub fn run_setup_wizard(
    target: Option<PathBuf>,
    pubkey_override: Option<String>,
    force: bool,
) -> Result<()> {
    // A folder named with `--target` comes first, shown as it is even when no game is there,
    // so Setup never quietly works on another folder. Then Setup started from a game folder (or
    // its bin\) works on that folder, so a player with two installs manages the one they opened
    // Setup from. Otherwise: the remembered folder. Heavy folder validation and drive auto-detect
    // run off the UI thread after the window opens so Setup stays responsive immediately.
    let explicit_target = target.is_some();
    let own_folder = std::env::current_exe()
        .ok()
        .and_then(|exe| program::own_install_folder(&exe));
    let remembered = default_saved_path_file()
        .as_deref()
        .and_then(load_saved_install_path);
    let initial_dir = target.or(own_folder).or(remembered).unwrap_or_default();
    let needs_initial_check = !initial_dir.as_os_str().is_empty();
    let wizard = WizardState::new_unvalidated(initial_dir, Vec::new());
    run_setup_wizard_with(
        wizard,
        pubkey_override,
        force,
        needs_initial_check,
        true,
        !explicit_target,
    )
}

/// Uninstall from Installed apps: Setup opens on `target_dir` with Uninstall chosen, so the
/// player sees what goes and confirms. A folder where AmericasM is no longer installed only
/// loses its Installed apps entry.
pub fn run_uninstall_wizard(target_dir: PathBuf) -> Result<()> {
    let installed = inspect_install(&target_dir, None)
        .map(|s| s.installed)
        .unwrap_or(false);
    if !installed {
        let _ = program::remove_registry_entries(&target_dir);
        remove_user_shortcuts(&target_dir);
        let leftovers = program::remove_program_files(&target_dir);
        let _ = program::remove_after_exit(&leftovers);
        show_info_box(
            "AmericasM",
            &format!(
                "AmericasM is not installed in {}.

It was removed from Installed apps.",
                target_dir.display()
            ),
        );
        return Ok(());
    }
    let mut wizard = WizardState::new(Some(target_dir), Vec::new());
    wizard.select_action(WizardAction::Uninstall);
    run_setup_wizard_with(wizard, None, false, false, false, false)
}

fn run_setup_wizard_with(
    wizard: WizardState,
    pubkey_override: Option<String>,
    force: bool,
    needs_initial_validation: bool,
    run_auto_detect: bool,
    auto_prefill_eligible: bool,
) -> Result<()> {
    let (launch_target, open_hub_target) = run_wizard_window(
        wizard,
        pubkey_override.clone(),
        force,
        needs_initial_validation,
        run_auto_detect,
        auto_prefill_eligible,
    )?;
    if let Some(target_dir) = open_hub_target {
        return run_quick_play_hub(Some(target_dir));
    }
    if let Some((target_dir, just_updated)) = launch_target {
        // Same path as the Play shortcut (visible progress and errors), without a second update
        // check right after Setup installed or updated.
        return run_launch_splash(Some(target_dir), pubkey_override, None, !just_updated);
    }
    Ok(())
}

fn run_wizard_window(
    wizard: WizardState,
    pubkey_override: Option<String>,
    force_install: bool,
    needs_initial_validation: bool,
    run_auto_detect: bool,
    auto_prefill_eligible: bool,
) -> Result<(Option<(PathBuf, bool)>, Option<PathBuf>)> {
    let _com = ComGuard::init();
    let candidate_tags = compute_candidate_tags(&wizard.detected_candidates);

    unsafe {
        let hinstance = GetModuleHandleW(null());
        let class_name = to_wide("AmericasMSetupWizardWnd");
        let icon_big = load_app_icon(hinstance, 32);
        let icon_small = load_app_icon(hinstance, 16);
        let cursor = LoadCursorW(null_mut(), IDC_ARROW);

        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0x0003, // CS_HREDRAW | CS_VREDRAW
            lpfnWndProc: Some(wizard_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: icon_big,
            hCursor: cursor,
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: icon_small,
        };
        RegisterClassExW(&wc);

        let sys_dpi = GetDpiForSystem().max(96);
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
        let (win_w, win_h) = outer_window_size(WIZARD_CLIENT_W, WIZARD_CLIENT_H, style, sys_dpi);
        let (x, y) = centered_origin(win_w, win_h);

        let state = Box::new(WizardWindowState {
            hwnd: null_mut(),
            edit_hwnd: null_mut(),
            edit_bg_brush: CreateSolidBrush(COL_BG_INSET),
            icon_small: load_app_icon(hinstance, scale(28, sys_dpi)),
            dpi: sys_dpi,
            fonts: FontSet::create(sys_dpi),
            wizard,
            pubkey_override,
            force_install,
            display_progress: 0.0,
            hits: Vec::new(),
            hovered: None,
            pressed: None,
            focus: None,
            focus_visible: false,
            tracking_mouse: false,
            suppress_edit_change: false,
            launch_after_close: false,
            launch_just_updated: false,
            open_hub_after_close: false,
            candidate_tags,
            details_copied: false,
            shortcut_summary: String::new(),
            validation_gen: 0,
            validation_pending: needs_initial_validation,
            pending_validate_dir: None,
            validation_tx: None,
            detect_running: run_auto_detect,
            auto_prefill_eligible,
            user_edited_path: false,
        });
        let state_ptr = Box::into_raw(state);

        let title = to_wide("AmericasM Setup");
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            style,
            x,
            y,
            win_w,
            win_h,
            null_mut(),
            null_mut(),
            hinstance,
            state_ptr.cast(),
        );
        if hwnd.is_null() {
            let st = Box::from_raw(state_ptr);
            DeleteObject(st.edit_bg_brush);
            anyhow::bail!("failed to create AmericasM Setup window");
        }

        apply_dark_titlebar(hwnd);
        if !icon_big.is_null() {
            SendMessageW(hwnd, WM_SETICON, 1, icon_big as LPARAM);
        }
        if !icon_small.is_null() {
            SendMessageW(hwnd, WM_SETICON, 0, icon_small as LPARAM);
        }
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);

        run_window_loop(hwnd, null_mut());

        let final_state = Box::from_raw(state_ptr);
        DeleteObject(final_state.edit_bg_brush);
        let launch_dir = final_state.launch_after_close.then(|| {
            (
                final_state.wizard.target_dir.clone(),
                final_state.launch_just_updated,
            )
        });
        let hub_dir = final_state
            .open_hub_after_close
            .then(|| final_state.wizard.target_dir.clone());
        Ok((launch_dir, hub_dir))
    }
}

unsafe extern "system" fn wizard_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let cs = lparam as *const windows_sys::Win32::UI::WindowsAndMessaging::CREATESTRUCTW;
            if !cs.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, (*cs).lpCreateParams as isize);
            }
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }

        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WizardWindowState;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let st = &mut *ptr;

        match msg {
            WM_CREATE => {
                st.hwnd = hwnd;
                let dpi = GetDpiForWindow(hwnd).max(96);
                if dpi != st.dpi {
                    st.set_dpi(dpi);
                    fit_window_to_dpi(
                        hwnd,
                        WIZARD_CLIENT_W,
                        WIZARD_CLIENT_H,
                        WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
                        dpi,
                    );
                }
                let edit_cls = to_wide("EDIT");
                let init_text = to_wide_path(&st.wizard.target_dir);
                let hinst = GetModuleHandleW(null());
                st.suppress_edit_change = true;
                st.edit_hwnd = CreateWindowExW(
                    0,
                    edit_cls.as_ptr(),
                    init_text.as_ptr(),
                    WS_CHILD | WS_TABSTOP | ES_AUTOHSCROLL,
                    0,
                    0,
                    100,
                    24,
                    hwnd,
                    EDIT_PATH_ID as usize as HMENU,
                    hinst,
                    null(),
                );
                st.suppress_edit_change = false;
                if !st.edit_hwnd.is_null() {
                    SendMessageW(st.edit_hwnd, WM_SETFONT, st.fonts.mono as WPARAM, 1);
                    let cue = to_wide("Paste or type the folder path");
                    SendMessageW(st.edit_hwnd, EM_SETCUEBANNER, 1, cue.as_ptr() as LPARAM);
                }
                st.sync_edit();
                st.start_validation_worker();
                if st.validation_pending {
                    let initial = st.wizard.target_dir.clone();
                    st.schedule_folder_validation(initial, false);
                }
                if st.detect_running {
                    st.start_detect_worker();
                }
                0
            }
            WM_DPICHANGED => {
                let dpi = (((wparam >> 16) & 0xFFFF) as u32).max(96);
                st.set_dpi(dpi);
                apply_suggested_rect(hwnd, lparam);
                st.sync_edit();
                st.invalidate();
                0
            }
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let hdc = BeginPaint(hwnd, &raw mut ps);
                let mut client: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &raw mut client);
                let w = (client.right - client.left).max(1);
                let h = (client.bottom - client.top).max(1);

                // Double-buffered paint: no flicker.
                let mem_dc = CreateCompatibleDC(hdc);
                let mem_bmp = CreateCompatibleBitmap(hdc, w, h);
                let old_bmp = SelectObject(mem_dc, mem_bmp);
                st.paint(mem_dc, client);
                BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
                SelectObject(mem_dc, old_bmp);
                DeleteObject(mem_bmp);
                DeleteDC(mem_dc);
                EndPaint(hwnd, &ps);
                0
            }
            WM_CTLCOLOREDIT => {
                let hdc = wparam as *mut core::ffi::c_void;
                SetTextColor(hdc, COL_TEXT_PRIMARY);
                SetBkColor(hdc, COL_BG_INSET);
                st.edit_bg_brush as LRESULT
            }
            WM_COMMAND => {
                let id = (wparam & 0xFFFF) as i32;
                let code = ((wparam >> 16) & 0xFFFF) as u32;
                if id == EDIT_PATH_ID && !st.edit_hwnd.is_null() && lparam as HWND == st.edit_hwnd {
                    match code {
                        EN_CHANGE if !st.suppress_edit_change => {
                            let txt = st.read_edit_text();
                            let trimmed = PathBuf::from(txt.trim());
                            st.user_edited_path = true;
                            if trimmed != st.wizard.target_dir {
                                st.schedule_folder_validation(trimmed, true);
                                st.invalidate();
                            }
                        }
                        EN_SETFOCUS => {
                            st.focus = Some(ControlId::EditPath);
                            st.invalidate();
                        }
                        EN_KILLFOCUS => st.invalidate(),
                        _ => {}
                    }
                }
                0
            }
            WM_MOUSEMOVE => {
                let (x, y) = lparam_point(lparam);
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
                let hit = st.hit_test(x, y);
                if hit != st.hovered {
                    st.hovered = hit;
                    st.invalidate();
                }
                0
            }
            WM_MOUSELEAVE => {
                st.tracking_mouse = false;
                if st.hovered.is_some() {
                    st.hovered = None;
                    st.invalidate();
                }
                0
            }
            WM_SETCURSOR => {
                if (lparam & 0xFFFF) as u32 == HTCLIENT {
                    let cur_id = if st.hovered.is_some_and(ControlId::shows_hand) {
                        IDC_HAND
                    } else {
                        IDC_ARROW
                    };
                    SetCursor(LoadCursorW(null_mut(), cur_id));
                    return 1;
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_LBUTTONDOWN => {
                let (x, y) = lparam_point(lparam);
                st.focus_visible = false;
                let hit = st.hit_test(x, y);
                if hit != Some(ControlId::EditPath) {
                    SetFocus(hwnd);
                }
                if hit.is_some() {
                    SetCapture(hwnd);
                    st.pressed = hit;
                }
                st.invalidate();
                0
            }
            WM_LBUTTONUP => {
                let (x, y) = lparam_point(lparam);
                let pressed = st.pressed.take();
                ReleaseCapture();
                if let Some(pid) = pressed {
                    if st.hit_test(x, y) == Some(pid) {
                        st.focus = Some(pid);
                        st.handle_click(pid);
                    } else {
                        st.invalidate();
                    }
                }
                0
            }
            WM_KEYDOWN => {
                let vk = wparam as u16;
                match vk {
                    VK_TAB => {
                        st.move_focus(GetKeyState(i32::from(VK_SHIFT)) < 0);
                        0
                    }
                    VK_RETURN => {
                        match st.focus {
                            Some(id) if st.focus_visible && id != ControlId::EditPath => {
                                st.handle_click(id);
                            }
                            _ => st.primary_action(),
                        }
                        0
                    }
                    VK_SPACE => {
                        if let Some(id) = st.focus
                            && st.focus_visible
                            && id != ControlId::EditPath
                        {
                            st.handle_click(id);
                        }
                        0
                    }
                    VK_ESCAPE => {
                        st.escape();
                        0
                    }
                    _ => DefWindowProcW(hwnd, msg, wparam, lparam),
                }
            }
            WM_CHAR => 0,
            WM_TIMER => {
                if wparam == TIMER_SMOOTH_PROGRESS && st.wizard.operation_running {
                    let target = st.wizard.progress_pct as f32;
                    if (target - st.display_progress).abs() > 0.4 {
                        st.display_progress += (target - st.display_progress) * 0.2;
                        st.invalidate();
                    }
                } else if wparam == TIMER_VALIDATE_DEBOUNCE {
                    st.flush_debounced_validation();
                }
                0
            }
            WM_APP_VALIDATION_DONE => {
                let (gen_id, inspection) = *Box::from_raw(lparam as *mut (u64, FolderInspection));
                st.apply_validation_result(gen_id, inspection);
                0
            }
            WM_APP_DETECT_DONE => {
                let (candidates, tags) =
                    *Box::from_raw(lparam as *mut (Vec<PathBuf>, Vec<String>));
                st.apply_detected_candidates(candidates, tags);
                0
            }
            WM_APP_WORKER_EVENT => {
                let ev = Box::from_raw(lparam as *mut WizardWorkerEvent);
                match *ev {
                    WizardWorkerEvent::Progress(pct, text) => {
                        st.wizard.push_progress(pct, text);
                        st.invalidate();
                    }
                    WizardWorkerEvent::Done(outcome) => {
                        KillTimer(hwnd, TIMER_SMOOTH_PROGRESS);
                        st.display_progress = 100.0;
                        st.wizard.finish(outcome);
                        st.shortcut_summary = shortcut_summary(&st.wizard.target_dir);
                        st.after_page_change();
                    }
                }
                0
            }
            WM_CLOSE => {
                st.close();
                0
            }
            WM_DESTROY => {
                KillTimer(hwnd, TIMER_SMOOTH_PROGRESS);
                KillTimer(hwnd, TIMER_VALIDATE_DEBOUNCE);
                st.validation_tx = None;
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

// -----------------------------------------------------------------------------
// Launcher splash: update check, then a silent game start with visible progress and errors
// -----------------------------------------------------------------------------

/// Follows `game` until its first frame: sends its start step every time it changes, commits
/// `pending_recent` ONLY on confirmed `Open`/`Joined`, and reports `BootStatusUnknown` instead of
/// a misleading `Launched` if startup times out or cannot be confirmed.
fn watch_game_start(
    mut game: LaunchedGame,
    mut pending_recent: Option<launch_watch::PendingRecentConnection>,
    send: &dyn Fn(SplashWorkerEvent),
) {
    use launch_watch::{BootStep, LaunchLifecycleStage, NO_REPORT_GIVE_UP, WATCH_LIMIT};
    use std::time::{Duration, Instant};

    let begun = Instant::now();
    let mut step = BootStep::Starting;
    let mut step_since = begun;
    let mut shown: Option<(BootStep, Option<&'static str>)> = None;
    let read_step = |game: &LaunchedGame| {
        game.data_dir
            .as_deref()
            .and_then(|dir| launch_watch::read_boot_step(dir, game.started))
    };
    let read_stage = |game: &LaunchedGame| {
        game.data_dir
            .as_deref()
            .and_then(|dir| launch_watch::read_launch_stage(dir, game.started))
    };
    loop {
        if let Some(now) = read_step(&game)
            && now > step
        {
            step = now;
            step_since = Instant::now();
        }
        if let Some(stage) = read_stage(&game)
            && stage.confirms_launch_history()
        {
            if let Some(ref mut pending) = pending_recent {
                pending.observe_stage(stage);
            }
            send(SplashWorkerEvent::Watching(
                BootStep::Open.percent(),
                launch_watch::describe(BootStep::Open, Duration::ZERO).0,
                None,
            ));
            thread::sleep(Duration::from_millis(700));
            send(SplashWorkerEvent::Launched);
            return;
        }
        match game.child.try_wait() {
            Ok(Some(status)) => {
                // The last report can land just before the exit.
                if let Some(stage) = read_stage(&game)
                    && stage.confirms_launch_history()
                {
                    if let Some(ref mut pending) = pending_recent {
                        pending.observe_stage(stage);
                    }
                    send(SplashWorkerEvent::Launched);
                    return;
                }
                let tail = launch_watch::log_tail(&game.log_file, 12);
                send(SplashWorkerEvent::GameClosed(launch_watch::exit_report(
                    step,
                    status.code(),
                    &tail,
                )));
                return;
            }
            Ok(None) => {}
            Err(_) => {
                send(SplashWorkerEvent::BootStatusUnknown(
                    launch_watch::unknown_boot_status_report(step, begun.elapsed()),
                ));
                return;
            }
        }
        let elapsed = begun.elapsed();
        if (step == BootStep::Starting && elapsed >= NO_REPORT_GIVE_UP) || elapsed >= WATCH_LIMIT {
            let _ = LaunchLifecycleStage::UnknownBootStatus;
            send(SplashWorkerEvent::BootStatusUnknown(
                launch_watch::unknown_boot_status_report(step, elapsed),
            ));
            return;
        }
        let (text, note) = launch_watch::describe(step, step_since.elapsed());
        if shown != Some((step, note)) {
            send(SplashWorkerEvent::Watching(step.percent(), text, note));
            shown = Some((step, note));
        }
        thread::sleep(Duration::from_millis(250));
    }
}

const SPLASH_CLIENT_W: i32 = 500;
const SPLASH_CLIENT_H: i32 = 204;

enum SplashWorkerEvent {
    Progress(u8, String),
    /// Updates have not been checked for a long time; stays on screen while the game starts.
    Warning(String),
    /// The game runs: its start step in words, and a note on why it can take a while.
    Watching(u8, String, Option<&'static str>),
    Launched,
    Failed(String),
    /// The game exited before its first frame ([`launch_watch::exit_report`]).
    GameClosed(String),
    /// The game was already running and was brought to the front (actionable, not a new join).
    AlreadyRunning,
    /// Boot confirmation timed out or could not be observed (actionable, not misleading green).
    BootStatusUnknown(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SplashControl {
    Retry,
    OpenSetup,
    Close,
    CopyDetails,
}

struct PendingSplashWatch {
    game: Option<LaunchedGame>,
    pending_recent: Option<launch_watch::PendingRecentConnection>,
}

struct SplashState {
    hwnd: HWND,
    icon: HICON,
    dpi: u32,
    fonts: FontSet,
    target_dir: PathBuf,
    pubkey_override: Option<String>,
    connect_target: Option<ConnectTarget>,
    check_updates: bool,
    target_pct: u8,
    display_pct: f32,
    status: String,
    /// Shown under the bar while the game starts slowly.
    note: Option<&'static str>,
    /// The stale-updates warning; kept apart from `status` so later progress does not replace it.
    warning: Option<String>,
    /// The game runs and the window follows its start.
    watching: bool,
    /// Optional pre-spawned game and/or deferred recent-server commit passed from Quick Play.
    pending_watch: Option<PendingSplashWatch>,
    error_message: Option<String>,
    /// The error is a game that closed while starting.
    game_closed: bool,
    details_copied: bool,
    hits: Vec<(SplashControl, RECT)>,
    hovered: Option<SplashControl>,
    pressed: Option<SplashControl>,
    focus: Option<SplashControl>,
    focus_visible: bool,
    tracking_mouse: bool,
}

impl SplashState {
    fn s(&self, px: i32) -> i32 {
        scale(px, self.dpi)
    }

    fn invalidate(&self) {
        if !self.hwnd.is_null() {
            unsafe {
                InvalidateRect(self.hwnd, null(), 0);
            }
        }
    }

    fn hit_test(&self, x: i32, y: i32) -> Option<SplashControl> {
        self.hits
            .iter()
            .rev()
            .find(|(_, r)| pt_in_rect(r, x, y))
            .map(|(id, _)| *id)
    }

    fn set_dpi(&mut self, dpi: u32) {
        if dpi != self.dpi {
            self.dpi = dpi;
            self.fonts = FontSet::create(dpi);
        }
    }

    /// Checks for updates (when enabled, or installs when nothing is installed yet), then starts
    /// the game. Also used by "Try again".
    fn start_worker(&mut self) {
        self.error_message = None;
        self.game_closed = false;
        self.note = None;
        self.warning = None;
        self.watching = false;
        self.details_copied = false;
        self.hits.clear();
        self.hovered = None;
        self.pressed = None;
        self.focus = None;
        self.target_pct = 6;
        self.display_pct = 2.0;
        self.status = "Getting ready...".to_owned();
        self.invalidate();

        let hwnd_raw = self.hwnd as usize;
        let target_dir = self.target_dir.clone();
        let pubkey_override = self.pubkey_override.clone();
        let connect_target = self.connect_target.clone();
        let check_updates = self.check_updates;
        let (pending_game, pending_recent) = match self.pending_watch.take() {
            Some(mut pw) => {
                let game = pw.game.take();
                let recent = pw.pending_recent.clone();
                if pw.pending_recent.is_some() {
                    self.pending_watch = Some(PendingSplashWatch {
                        game: None,
                        pending_recent: pw.pending_recent,
                    });
                }
                (game, recent)
            }
            None => (None, None),
        };
        thread::spawn(move || {
            let send = |ev: SplashWorkerEvent| {
                let boxed = Box::into_raw(Box::new(ev));
                unsafe {
                    if PostMessageW(hwnd_raw as HWND, WM_APP_WORKER_EVENT, 0, boxed as LPARAM) == 0
                    {
                        drop(Box::from_raw(boxed));
                    }
                }
            };

            if let Some(game) = pending_game {
                watch_game_start(game, pending_recent, &send);
                return;
            }

            if let Err(err) =
                americasm_installer::ensure_update_recovered_for(&target_dir, "launch")
            {
                send(SplashWorkerEvent::Failed(err.to_string()));
                return;
            }
            let _ = cleanup_stale_old_files(&target_dir);
            let eff = resolve_effective_launch_settings(&target_dir, connect_target.is_some());
            let pubkey_res = resolve_release_pubkey(pubkey_override.as_deref());
            let signed_state = pubkey_res
                .as_ref()
                .ok()
                .and_then(|pk| inspect_signed_install_state(&target_dir, pk).ok());
            let installed_verified =
                matches!(signed_state, Some(SignedInstallState::Current { .. }));
            let installed_for_offline = installed_verified
                || (americasm_installer::unverified_launch_allowed()
                    && inspect_install(&target_dir, None)
                        .map(|s| s.installed)
                        .unwrap_or(false));
            let needs_repair = matches!(signed_state, Some(SignedInstallState::Repairable { .. }));
            let mut updated = false;
            if !installed_for_offline || (check_updates && eff.auto_update_on_launch) {
                send(SplashWorkerEvent::Progress(
                    12,
                    if installed_verified {
                        "Checking for updates..."
                    } else if needs_repair {
                        "Repairing installed files..."
                    } else {
                        "Downloading AmericasM..."
                    }
                    .to_owned(),
                ));
                let res = pubkey_res
                    .map_err(|e| (false, format!("Invalid Ed25519 release public key: {e}")))
                    .and_then(|pubkey| {
                        perform_signed_github_update_with_progress(
                            &target_dir,
                            &pubkey,
                            None,
                            !installed_for_offline,
                            |pct, msg| {
                                let mapped = 12 + ((u16::from(pct) * 70) / 100) as u8;
                                send(SplashWorkerEvent::Progress(mapped, msg.to_owned()));
                            },
                        )
                        .map(|report| report.is_some())
                        .map_err(|e| {
                            let applying =
                                americasm_installer::update_health::error_means_check_worked(&e);
                            (applying, e.to_string())
                        })
                    });
                updated = matches!(res, Ok(true));
                // Remember whether the check worked, so weeks of failures are not silent. A
                // failure to install is not a failure to check.
                if let Some(path) = americasm_installer::update_health::update_check_path() {
                    let worked = match &res {
                        Ok(_) => true,
                        Err((applying, _)) => *applying,
                    };
                    americasm_installer::update_health::note_check_result(
                        &path,
                        worked,
                        unix_now(),
                    );
                }
                if let Err((applying, err)) = res {
                    if target_dir
                        .join(americasm_installer::UPDATE_JOURNAL_FILENAME)
                        .exists()
                    {
                        send(SplashWorkerEvent::Failed(err));
                        return;
                    }
                    if installed_for_offline && !applying {
                        // Offline or the download server is down: nothing was changed, and the
                        // installed version is checked again before it starts. After a week of
                        // failures the message says so.
                        let stale = americasm_installer::update_health::update_check_path()
                            .and_then(|p| {
                                americasm_installer::update_health::notice_at(&p, unix_now())
                            });
                        send(SplashWorkerEvent::Progress(
                            84,
                            "Couldn't check for updates. Starting your installed version..."
                                .to_owned(),
                        ));
                        if let Some(stale) = stale {
                            send(SplashWorkerEvent::Warning(stale));
                        }
                    } else if installed_for_offline {
                        // The download was fine but installing it failed. The update undoes
                        // itself; the check before the start shows whether the installed
                        // version is whole again.
                        send(SplashWorkerEvent::Progress(
                            84,
                            "The update could not be installed. Checking your installed version..."
                                .to_owned(),
                        ));
                    } else {
                        send(SplashWorkerEvent::Failed(err));
                        return;
                    }
                }
            }

            // The first start of a new version (an older updater may have installed it) moves
            // the folder to AmericasM.exe and removes files of earlier versions; an update also
            // refreshes the record of installed files and the Installed apps entry.
            let tidy = program::tidy_install(&target_dir, updated);
            if (tidy.program_exe_created || updated)
                && let Some(exe) = &tidy.program_exe
            {
                program::register_program(&target_dir, exe);
            }
            // An update also points older shortcuts at the launcher instead of the game.
            if tidy.program_exe_created || updated {
                let _ = refresh_own_shortcuts(&target_dir);
            }

            send(SplashWorkerEvent::Progress(
                90,
                "Starting the game...".to_owned(),
            ));
            match spawn_game_silent_with_server(
                hwnd_raw as HWND,
                &target_dir,
                connect_target.as_ref(),
            ) {
                Ok(game) => watch_game_start(game, pending_recent, &send),
                Err(err) if err.downcast_ref::<GameAlreadyRunning>().is_some() => {
                    send(SplashWorkerEvent::AlreadyRunning);
                }
                Err(err) => {
                    send(SplashWorkerEvent::Failed(format!("{err:#}")));
                }
            }
        });
    }

    fn click(&mut self, id: SplashControl) {
        match id {
            SplashControl::Retry => self.start_worker(),
            SplashControl::OpenSetup => {
                if open_setup_window(Some(&self.target_dir)) {
                    unsafe { DestroyWindow(self.hwnd) };
                }
            }
            SplashControl::Close => unsafe {
                DestroyWindow(self.hwnd);
            },
            SplashControl::CopyDetails => {
                if let Some(err) = &self.error_message {
                    let text = format!(
                        "AmericasM {}\nFolder: {}\n{}",
                        env!("CARGO_PKG_VERSION"),
                        self.target_dir.display(),
                        err
                    );
                    self.details_copied = copy_text_to_clipboard(self.hwnd, &text);
                    self.invalidate();
                }
            }
        }
    }

    fn move_focus(&mut self, backwards: bool) {
        let order: Vec<SplashControl> = self.hits.iter().map(|(id, _)| *id).collect();
        if order.is_empty() {
            return;
        }
        let n = order.len();
        let next = match self.focus.and_then(|f| order.iter().position(|x| *x == f)) {
            Some(i) if backwards => (i + n - 1) % n,
            Some(i) => (i + 1) % n,
            None if backwards => n - 1,
            None => 0,
        };
        self.focus = Some(order[next]);
        self.focus_visible = true;
        self.invalidate();
    }

    unsafe fn button(
        &mut self,
        hdc: *mut core::ffi::c_void,
        id: SplashControl,
        r: RECT,
        label: &str,
        kind: BtnKind,
    ) {
        let st = BtnState {
            hovered: self.hovered == Some(id),
            pressed: self.pressed == Some(id),
            focused: self.focus_visible && self.focus == Some(id),
            disabled: false,
        };
        unsafe { paint_button(hdc, &self.fonts, self.dpi, &r, label, kind, st) };
        self.hits.push((id, r));
    }

    unsafe fn paint(&mut self, hdc: *mut core::ffi::c_void, w: i32, h: i32) {
        self.hits.clear();
        let pad = self.s(24);
        let failed = self.error_message.is_some();
        unsafe {
            draw_flat_box(hdc, &mk_rect(0, 0, w, h), COL_BG_TOPBAR, COL_BORDER);
            fill_solid(
                hdc,
                &mk_rect(1, 1, w - 2, self.s(3)),
                if failed {
                    COL_STATUS_DANGER
                } else {
                    COL_BRAND_GREEN
                },
            );
            // Keep the full width for recovery actions and multi-line notices.
            let w = if !failed && self.note.is_none() && self.warning.is_none() && !self.watching {
                let edge = w - self.s(172);
                if cover::draw(hdc, mk_rect(edge, 1, w - edge - 1, h - 2)) {
                    edge
                } else {
                    w
                }
            } else {
                w
            };
            draw_brand_mark(hdc, self.icon, pad, self.s(24), self.s(32));
            let text_x = pad + self.s(44);
            draw_text(
                hdc,
                self.fonts.title,
                COL_TEXT_PRIMARY,
                "AmericasM",
                mk_rect(text_x, self.s(18), w - text_x - pad, self.s(28)),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            let subtitle = match &self.connect_target {
                Some(t) => format!("Joining {}", t.to_server_addr()),
                None => "Starting multiplayer".to_owned(),
            };
            draw_text(
                hdc,
                self.fonts.small,
                COL_TEXT_SECONDARY,
                &subtitle,
                mk_rect(text_x, self.s(44), w - text_x - pad, self.s(18)),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );

            if let Some(err) = self.error_message.clone() {
                let fe = if self.game_closed {
                    FriendlyError {
                        title: "The game closed while starting",
                        hint: "It closed before its window opened. Try again. If it keeps happening, press Copy details and share the text when you ask for help.",
                    }
                } else {
                    friendly_error(&err)
                };
                draw_text(
                    hdc,
                    self.fonts.body_bold,
                    COL_STATUS_DANGER,
                    fe.title,
                    mk_rect(pad, self.s(80), w - pad * 2, self.s(22)),
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
                draw_text(
                    hdc,
                    self.fonts.small,
                    COL_TEXT_SECONDARY,
                    fe.hint,
                    mk_rect(pad, self.s(104), w - pad * 2, self.s(34)),
                    DT_LEFT | DT_WORDBREAK | DT_EDITCONTROL | DT_END_ELLIPSIS,
                );
                let btn_h = self.s(32);
                let by = h - self.s(20) - btn_h;
                let mut right = w - pad;
                for (id, label, kind) in [
                    (SplashControl::Retry, "Try again", BtnKind::Primary),
                    (SplashControl::OpenSetup, "Open Setup", BtnKind::Secondary),
                    (SplashControl::Close, "Close", BtnKind::Secondary),
                ] {
                    let bw = button_width(hdc, &self.fonts, label, kind, self.dpi);
                    self.button(hdc, id, mk_rect(right - bw, by, bw, btn_h), label, kind);
                    right -= bw + self.s(10);
                }
                let copy_label = if self.details_copied {
                    "Copied"
                } else {
                    "Copy details"
                };
                let bw = button_width(hdc, &self.fonts, copy_label, BtnKind::Ghost, self.dpi);
                self.button(
                    hdc,
                    SplashControl::CopyDetails,
                    mk_rect(pad - self.s(12), by, bw, btn_h),
                    copy_label,
                    BtnKind::Ghost,
                );
            } else {
                draw_text(
                    hdc,
                    self.fonts.body,
                    COL_TEXT_SECONDARY,
                    &self.status,
                    mk_rect(pad, self.s(94), w - pad * 2, self.s(22)),
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
                let bar = mk_rect(pad, self.s(126), w - pad * 2, self.s(6));
                draw_flat_box(hdc, &bar, COL_BG_INSET, COL_BORDER);
                let pct = self.display_pct.round().clamp(0.0, 100.0) as i32;
                let fill_w = ((bar.right - bar.left - 2) * pct) / 100;
                if fill_w > 0 {
                    fill_solid(
                        hdc,
                        &mk_rect(bar.left + 1, bar.top + 1, fill_w, bar.bottom - bar.top - 2),
                        COL_BRAND_GREEN,
                    );
                }
                // While the game starts, Close leaves it running and closes this window.
                let mut note_right = w - pad;
                if self.watching {
                    let btn_h = self.s(32);
                    let bw = button_width(hdc, &self.fonts, "Close", BtnKind::Ghost, self.dpi);
                    let r = mk_rect(w - pad - bw + self.s(12), h - self.s(16) - btn_h, bw, btn_h);
                    self.button(hdc, SplashControl::Close, r, "Close", BtnKind::Ghost);
                    note_right = r.left - self.s(8);
                }
                // The stale-updates warning outranks the slow-start note.
                if let Some(warning) = &self.warning {
                    draw_text(
                        hdc,
                        self.fonts.small,
                        COL_STATUS_WARN,
                        warning,
                        mk_rect(pad, self.s(142), (note_right - pad).max(0), self.s(48)),
                        DT_LEFT | DT_WORDBREAK | DT_EDITCONTROL | DT_END_ELLIPSIS,
                    );
                } else if let Some(note) = self.note {
                    draw_text(
                        hdc,
                        self.fonts.small,
                        COL_TEXT_SECONDARY,
                        note,
                        mk_rect(pad, self.s(144), (note_right - pad).max(0), self.s(36)),
                        DT_LEFT | DT_WORDBREAK | DT_EDITCONTROL | DT_END_ELLIPSIS,
                    );
                }
            }
        }
    }
}

/// Play shortcut: checks for signed updates (when enabled), then starts the game with
/// multiplayer settings kept apart from singleplayer, showing progress and any error.
pub fn run_silent_launcher_splash(
    target_override: Option<PathBuf>,
    pubkey_override: Option<String>,
) -> Result<()> {
    run_launch_splash(target_override, pubkey_override, None, true)
}

/// Same as [`run_silent_launcher_splash`], joining the validated `americasm://connect/` server.
pub fn run_silent_launcher_splash_with_server(
    target_override: Option<PathBuf>,
    pubkey_override: Option<String>,
    connect_target: Option<ConnectTarget>,
) -> Result<()> {
    run_launch_splash(target_override, pubkey_override, connect_target, true)
}

fn run_launch_splash(
    target_override: Option<PathBuf>,
    pubkey_override: Option<String>,
    connect_target: Option<ConnectTarget>,
    check_updates: bool,
) -> Result<()> {
    run_splash_window(
        target_override,
        pubkey_override,
        connect_target,
        check_updates,
        None,
    )
}

/// Runs the unified launch preflight + watch splash for Quick Play (F06/F07).
fn run_quick_play_launch_splash(
    target_dir: PathBuf,
    connect_target: Option<ConnectTarget>,
    pending_recent: Option<launch_watch::PendingRecentConnection>,
) -> Result<()> {
    let pending_watch = pending_recent.map(|pr| PendingSplashWatch {
        game: None,
        pending_recent: Some(pr),
    });
    run_splash_window(Some(target_dir), None, connect_target, true, pending_watch)
}

fn run_splash_window(
    target_override: Option<PathBuf>,
    pubkey_override: Option<String>,
    connect_target: Option<ConnectTarget>,
    check_updates: bool,
    pending_watch: Option<PendingSplashWatch>,
) -> Result<()> {
    set_launch_pubkey_override(pubkey_override.as_deref());
    // A second Play (a double-click on the shortcut) shows the launcher that is already open
    // instead of starting the game twice.
    let class = to_wide("AmericasMLaunchSplashWnd");
    let open =
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW(class.as_ptr(), null()) };
    if !open.is_null() && !pending_watch.as_ref().is_some_and(|pw| pw.game.is_some()) {
        bring_to_front(open);
        return Ok(());
    }
    // No game folder to start: Setup finds the game or installs AmericasM, instead of a launcher
    // that closes without a word.
    let target_dir = match resolve_launch_target(target_override) {
        Ok(dir) => dir,
        Err(err) => {
            if open_setup_window(None) {
                return Ok(());
            }
            return Err(err);
        }
    };

    unsafe {
        let hinstance = GetModuleHandleW(null());
        let class_name = to_wide("AmericasMLaunchSplashWnd");
        let icon_big = load_app_icon(hinstance, 32);
        let icon_small = load_app_icon(hinstance, 16);
        let cursor = LoadCursorW(null_mut(), IDC_ARROW);

        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0x0003,
            lpfnWndProc: Some(splash_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: icon_big,
            hCursor: cursor,
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: icon_small,
        };
        RegisterClassExW(&wc);

        let sys_dpi = GetDpiForSystem().max(96);
        let (win_w, win_h) = outer_window_size(SPLASH_CLIENT_W, SPLASH_CLIENT_H, WS_POPUP, sys_dpi);
        let (x, y) = centered_origin(win_w, win_h);

        let state = Box::new(SplashState {
            hwnd: null_mut(),
            icon: load_app_icon(hinstance, scale(32, sys_dpi)),
            dpi: sys_dpi,
            fonts: FontSet::create(sys_dpi),
            target_dir,
            pubkey_override,
            connect_target,
            check_updates,
            target_pct: 6,
            display_pct: 2.0,
            status: "Getting ready...".to_owned(),
            note: None,
            warning: None,
            watching: false,
            pending_watch,
            error_message: None,
            game_closed: false,
            details_copied: false,
            hits: Vec::new(),
            hovered: None,
            pressed: None,
            focus: None,
            focus_visible: false,
            tracking_mouse: false,
        });
        let state_ptr = Box::into_raw(state);

        let title = to_wide("AmericasM");
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            x,
            y,
            win_w,
            win_h,
            null_mut(),
            null_mut(),
            hinstance,
            state_ptr.cast(),
        );
        if hwnd.is_null() {
            drop(Box::from_raw(state_ptr));
            anyhow::bail!("failed to create AmericasM launcher window");
        }
        if !icon_big.is_null() {
            SendMessageW(hwnd, WM_SETICON, 1, icon_big as LPARAM);
        }
        if !icon_small.is_null() {
            SendMessageW(hwnd, WM_SETICON, 0, icon_small as LPARAM);
        }
        ShowWindow(hwnd, SW_SHOW);
        SetTimer(hwnd, TIMER_SMOOTH_PROGRESS, 30, None);
        (*state_ptr).start_worker();

        run_window_loop(hwnd, null_mut());

        drop(Box::from_raw(state_ptr));
        Ok(())
    }
}

fn resolve_launch_target(target_override: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(dir) = target_override {
        return Ok(dir);
    }
    if let Some(layout) = AppDataLayout::resolve()
        && let Ok(cfg) = read_appdata_launcher_config(&layout)
        && let Some(dir) = cfg.target_runtime_dir
        && dir.is_dir()
    {
        return Ok(dir);
    }
    if let Some(saved) = default_saved_path_file()
        .as_deref()
        .and_then(load_saved_install_path)
    {
        return Ok(saved);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        return Ok(parent.to_path_buf());
    }
    anyhow::bail!("could not find the launcher folder: open AmericasM Setup to install or pick it")
}

unsafe extern "system" fn splash_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let cs = lparam as *const windows_sys::Win32::UI::WindowsAndMessaging::CREATESTRUCTW;
            if !cs.is_null() {
                let ptr = (*cs).lpCreateParams as *mut SplashState;
                if !ptr.is_null() {
                    (*ptr).hwnd = hwnd;
                }
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
            }
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut SplashState;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let st = &mut *ptr;

        match msg {
            WM_CREATE => {
                st.hwnd = hwnd;
                let dpi = GetDpiForWindow(hwnd).max(96);
                if dpi != st.dpi {
                    st.set_dpi(dpi);
                    fit_window_to_dpi(hwnd, SPLASH_CLIENT_W, SPLASH_CLIENT_H, WS_POPUP, dpi);
                }
                0
            }
            WM_DPICHANGED => {
                st.set_dpi((((wparam >> 16) & 0xFFFF) as u32).max(96));
                apply_suggested_rect(hwnd, lparam);
                st.invalidate();
                0
            }
            WM_NCHITTEST => {
                // The window has no title bar: drag it from anywhere that isn't a button.
                let hit = DefWindowProcW(hwnd, msg, wparam, lparam);
                if hit == HTCLIENT as LRESULT {
                    let (sx, sy) = lparam_point(lparam);
                    let mut pt = POINT { x: sx, y: sy };
                    ScreenToClient(hwnd, &raw mut pt);
                    if st.hit_test(pt.x, pt.y).is_none() {
                        return HTCAPTION as LRESULT;
                    }
                }
                hit
            }
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let hdc = BeginPaint(hwnd, &raw mut ps);
                let mut client: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &raw mut client);
                let w = (client.right - client.left).max(1);
                let h = (client.bottom - client.top).max(1);
                let mem_dc = CreateCompatibleDC(hdc);
                let mem_bmp = CreateCompatibleBitmap(hdc, w, h);
                let old_bmp = SelectObject(mem_dc, mem_bmp);
                st.paint(mem_dc, w, h);
                BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
                SelectObject(mem_dc, old_bmp);
                DeleteObject(mem_bmp);
                DeleteDC(mem_dc);
                EndPaint(hwnd, &ps);
                0
            }
            WM_MOUSEMOVE => {
                let (x, y) = lparam_point(lparam);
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
                let hit = st.hit_test(x, y);
                if hit != st.hovered {
                    st.hovered = hit;
                    st.invalidate();
                }
                0
            }
            WM_MOUSELEAVE => {
                st.tracking_mouse = false;
                if st.hovered.is_some() {
                    st.hovered = None;
                    st.invalidate();
                }
                0
            }
            WM_SETCURSOR => {
                if (lparam & 0xFFFF) as u32 == HTCLIENT && st.hovered.is_some() {
                    SetCursor(LoadCursorW(null_mut(), IDC_HAND));
                    return 1;
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_LBUTTONDOWN => {
                let (x, y) = lparam_point(lparam);
                st.focus_visible = false;
                st.pressed = st.hit_test(x, y);
                if st.pressed.is_some() {
                    SetCapture(hwnd);
                    st.invalidate();
                }
                0
            }
            WM_LBUTTONUP => {
                let (x, y) = lparam_point(lparam);
                let pressed = st.pressed.take();
                ReleaseCapture();
                if let Some(id) = pressed {
                    if st.hit_test(x, y) == Some(id) {
                        st.click(id);
                    } else {
                        st.invalidate();
                    }
                }
                0
            }
            WM_KEYDOWN => {
                if st.error_message.is_none() && st.watching && wparam as u16 == VK_ESCAPE {
                    DestroyWindow(hwnd);
                } else if st.error_message.is_some() {
                    match wparam as u16 {
                        VK_ESCAPE => {
                            DestroyWindow(hwnd);
                        }
                        VK_RETURN => match st.focus {
                            Some(id) if st.focus_visible => st.click(id),
                            _ => st.click(SplashControl::Retry),
                        },
                        VK_SPACE => {
                            if let Some(id) = st.focus
                                && st.focus_visible
                            {
                                st.click(id);
                            }
                        }
                        VK_TAB => st.move_focus(GetKeyState(i32::from(VK_SHIFT)) < 0),
                        _ => {}
                    }
                }
                0
            }
            WM_TIMER => {
                if wparam == TIMER_SMOOTH_PROGRESS && st.error_message.is_none() {
                    let target = f32::from(st.target_pct);
                    if (target - st.display_pct).abs() > 0.4 {
                        st.display_pct += (target - st.display_pct) * 0.2;
                        st.invalidate();
                    }
                }
                0
            }
            WM_APP_WORKER_EVENT => {
                let ev = Box::from_raw(lparam as *mut SplashWorkerEvent);
                match *ev {
                    SplashWorkerEvent::Progress(pct, text) => {
                        st.target_pct = pct;
                        st.status = text;
                        st.invalidate();
                    }
                    SplashWorkerEvent::Warning(text) => {
                        st.warning = Some(text);
                        st.invalidate();
                    }
                    SplashWorkerEvent::Watching(pct, text, note) => {
                        st.watching = true;
                        st.target_pct = pct;
                        st.status = text;
                        st.note = note;
                        st.invalidate();
                    }
                    SplashWorkerEvent::Launched => {
                        DestroyWindow(hwnd);
                    }
                    SplashWorkerEvent::Failed(err) => {
                        st.watching = false;
                        st.error_message = Some(err);
                        st.invalidate();
                    }
                    SplashWorkerEvent::GameClosed(report) => {
                        st.watching = false;
                        st.game_closed = true;
                        st.error_message = Some(report);
                        st.invalidate();
                    }
                    SplashWorkerEvent::AlreadyRunning => {
                        st.watching = false;
                        st.game_closed = false;
                        st.error_message = Some(
                            "AmericasM is already running and was brought to the front. Close the running game first, then press Try again to launch with your chosen server."
                                .to_owned(),
                        );
                        st.invalidate();
                    }
                    SplashWorkerEvent::BootStatusUnknown(report) => {
                        st.watching = false;
                        st.game_closed = false;
                        st.error_message = Some(report);
                        st.invalidate();
                    }
                }
                0
            }
            WM_DESTROY => {
                KillTimer(hwnd, TIMER_SMOOTH_PROGRESS);
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

// -----------------------------------------------------------------------------
// Quick Play: Internet, LAN, favorites, recent servers and direct connect
// -----------------------------------------------------------------------------

#[cfg(test)]
#[path = "wizard_paint_tests.rs"]
mod wizard_paint_tests;

/// Opens the AmericasM launcher: Home, servers with live ping, favorites, recent servers,
/// direct connect and settings.
pub fn run_quick_play_hub(target_override: Option<PathBuf>) -> Result<()> {
    launcher::run(target_override)
}

/// Builds the wizard completion outcome when the updater reports no newer version was needed.
/// Uses the full signed installed-state check so a missing/damaged file is never shown as
/// "verified".
fn resolve_wizard_up_to_date_outcome(
    target_dir: &Path,
    expected_pubkey_hex: &str,
    shortcuts_created: usize,
) -> WizardOutcome {
    match inspect_signed_install_state(target_dir, expected_pubkey_hex) {
        Ok(SignedInstallState::Current {
            version,
            asi_blake3_hex,
        }) => WizardOutcome::Installed {
            version,
            blake3_short: asi_blake3_hex.chars().take(16).collect(),
            already_up_to_date: true,
            shortcuts_created,
        },
        Ok(SignedInstallState::Repairable { reason, .. })
        | Ok(SignedInstallState::Unknown { reason }) => WizardOutcome::Failed {
            message: format!(
                "Installed AmericasM files failed verification: {reason}. Choose Repair to download a fresh copy."
            ),
        },
        Err(err) => WizardOutcome::Failed {
            message: format!("{err}"),
        },
    }
}

#[cfg(test)]
mod gui_setup_tests {
    use super::*;
    use americasm_installer::{
        ASI_FILENAME, MODS_SUBDIR, SIGNATURES_TOML_FILENAME, StagedUpdatePayload,
        apply_verified_staged_update,
    };
    use americasm_proto::{PlayerIdentity, encode_ed25519_pubkey_hex, sign_asi_bytes};

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "americasm_gui_setup_{label}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn f02_wizard_up_to_date_never_shows_verified_for_missing_or_damaged_asi() {
        let target = temp_dir("f02_gui");
        let signer = PlayerIdentity::generate().unwrap();
        let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
        let asi = b"MZ-VALID-GUI-TEST-ASI";
        let toml = b"[signatures]\nversion = \"1.5.2\"\n";
        let payload = StagedUpdatePayload {
            version: "1.5.2".to_owned(),
            asi_asset_name: ASI_FILENAME.to_owned(),
            asi_bytes: asi.to_vec(),
            asi_sig_json: sign_asi_bytes(asi, ASI_FILENAME, "1.5.2", &signer)
                .unwrap()
                .to_json(),
            signatures_toml: Some((
                toml.to_vec(),
                sign_asi_bytes(toml, SIGNATURES_TOML_FILENAME, "1.5.2", &signer)
                    .unwrap()
                    .to_json(),
            )),
            setup_exe: None,
            load_proxy: None,
        };
        apply_verified_staged_update(&target, &payload, &pubkey_hex).unwrap();

        // Remove ASI while keeping valid sidecar: must fail, never return "verified".
        std::fs::remove_file(target.join(MODS_SUBDIR).join(ASI_FILENAME)).unwrap();
        let missing = resolve_wizard_up_to_date_outcome(&target, &pubkey_hex, 0);
        assert!(
            matches!(missing, WizardOutcome::Failed { ref message } if message.contains(ASI_FILENAME)),
            "missing ASI must fail with artifact name, never show 'verified'; got {missing:?}"
        );

        // Corrupt ASI while keeping valid sidecar: must fail, never report Installed.
        std::fs::write(target.join(MODS_SUBDIR).join(ASI_FILENAME), b"TAMPERED").unwrap();
        let damaged = resolve_wizard_up_to_date_outcome(&target, &pubkey_hex, 0);
        assert!(
            matches!(damaged, WizardOutcome::Failed { ref message } if message.contains(ASI_FILENAME)),
            "damaged ASI must fail with artifact name; got {damaged:?}"
        );

        let _ = std::fs::remove_dir_all(&target);
    }

    #[test]
    fn f03_launch_check_surfaces_recovery_error_and_preserves_journal() {
        let target = temp_dir("f03_launch_corrupt_journal");
        let signer = PlayerIdentity::generate().unwrap();
        let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
        let asi = b"MZ-VALID-LAUNCH-ASI";
        let toml = b"[signatures]\nversion = \"1.5.2\"\n";
        let payload = StagedUpdatePayload {
            version: "1.5.2".to_owned(),
            asi_asset_name: ASI_FILENAME.to_owned(),
            asi_bytes: asi.to_vec(),
            asi_sig_json: sign_asi_bytes(asi, ASI_FILENAME, "1.5.2", &signer)
                .unwrap()
                .to_json(),
            signatures_toml: Some((
                toml.to_vec(),
                sign_asi_bytes(toml, SIGNATURES_TOML_FILENAME, "1.5.2", &signer)
                    .unwrap()
                    .to_json(),
            )),
            setup_exe: None,
            load_proxy: None,
        };
        apply_verified_staged_update(&target, &payload, &pubkey_hex).unwrap();

        let journal_path = target.join(americasm_installer::UPDATE_JOURNAL_FILENAME);
        std::fs::write(&journal_path, b"NOT-A-VALID-JOURNAL\n").unwrap();

        let err = check_installed_files_before_launch(&target)
            .expect_err("launch check must fail when journal is damaged");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("damaged") && msg.contains("preserved"),
            "launch check must surface the specific recovery failure and preservation notice, not swallow recovery error; got: {msg}"
        );
        assert!(
            journal_path.is_file(),
            "launch check must preserve journal on recovery failure"
        );

        let _ = std::fs::remove_dir_all(&target);
    }

    #[test]
    fn wizard_folder_validation_is_non_blocking_and_drops_stale_generations() {
        let game_dir = temp_dir("wizard_non_blocking_game_dir");
        let host_dir = temp_dir("wizard_non_blocking_host_dir");
        std::fs::create_dir_all(host_dir.join("bin")).unwrap();
        std::fs::write(host_dir.join("bin").join("larp.exe"), b"MZ").unwrap();
        std::fs::write(host_dir.join("game-dir.txt"), format!("{}\n", game_dir.display())).unwrap();

        // Create a 120 MB `game_scarlett_master.exe` matching a real game install folder.
        let exe = game_dir.join(americasm_installer::game_dir::GAME_EXE_FILENAME);
        let f = std::fs::File::create(&exe).unwrap();
        f.set_len(120 * 1024 * 1024).unwrap();
        drop(f);

        let (tx, rx) = mpsc::channel();
        let mut st = WizardWindowState {
            hwnd: null_mut(),
            edit_hwnd: null_mut(),
            edit_bg_brush: null_mut(),
            icon_small: null_mut(),
            dpi: 96,
            fonts: FontSet::create(96),
            wizard: WizardState::new_unvalidated(PathBuf::new(), Vec::new()),
            pubkey_override: None,
            force_install: false,
            display_progress: 0.0,
            hits: Vec::new(),
            hovered: None,
            pressed: None,
            focus: None,
            focus_visible: false,
            tracking_mouse: false,
            suppress_edit_change: false,
            launch_after_close: false,
            launch_just_updated: false,
            open_hub_after_close: false,
            candidate_tags: Vec::new(),
            details_copied: false,
            shortcut_summary: String::new(),
            validation_gen: 0,
            validation_pending: false,
            pending_validate_dir: None,
            validation_tx: Some(tx),
            detect_running: false,
            auto_prefill_eligible: false,
            user_edited_path: false,
        };

        // Scheduling validation on the UI thread must return immediately (< 5 ms) with zero disk scan.
        let t0 = std::time::Instant::now();
        st.schedule_folder_validation(game_dir.clone(), false);
        let ui_elapsed = t0.elapsed();
        assert!(
            ui_elapsed < std::time::Duration::from_millis(5),
            "schedule_folder_validation blocked UI thread for {ui_elapsed:?}"
        );
        assert!(st.validation_pending);
        let (gen1, queued_dir1) = rx.try_recv().expect("first validation job queued");
        assert_eq!(queued_dir1, game_dir);

        // User picks a newer folder before job 1 finishes -> job 1's result must be ignored.
        st.schedule_folder_validation(host_dir.clone(), false);
        let (gen2, queued_dir2) = rx.try_recv().expect("second validation job queued");
        assert_eq!(queued_dir2, host_dir);
        assert_ne!(gen1, gen2);

        // Run both inspections off-thread (proving `game_dir` with 120 MB exe is also instant).
        let t_check = std::time::Instant::now();
        let stale_insp = inspect_folder_for_wizard(&queued_dir1);
        let check_elapsed = t_check.elapsed();
        assert!(
            check_elapsed < std::time::Duration::from_millis(100),
            "inspect_folder_for_wizard on 120 MB game dir took {check_elapsed:?}"
        );
        assert!(
            matches!(stale_insp.validation, FolderValidation::NeedsAttention { ref summary } if summary.contains("game_scarlett_master.exe")),
            "expected helpful game-files guidance, got {:?}",
            stale_insp.validation
        );

        // Delivering stale generation must NOT overwrite the newer target or clear pending state.
        st.apply_validation_result(gen1, stale_insp);
        assert!(st.validation_pending);
        assert_eq!(st.wizard.target_dir, host_dir);

        // Delivering the latest generation settles cleanly and enables proceeding.
        let fresh_insp = inspect_folder_for_wizard(&queued_dir2);
        st.apply_validation_result(gen2, fresh_insp);
        assert!(!st.validation_pending);
        assert!(st.wizard.validation.can_proceed());
        assert!(matches!(st.wizard.validation, FolderValidation::Valid { .. }));

        let _ = std::fs::remove_dir_all(&game_dir);
        let _ = std::fs::remove_dir_all(&host_dir);
    }

    #[test]
    fn wizard_auto_prefills_first_detected_runner_and_tags_all_supported_runners() {
        let root = temp_dir("wizard_auto_prefill");
        let raw_game = root.join("RawGame");
        std::fs::create_dir_all(&raw_game).unwrap();
        std::fs::write(
            raw_game.join(americasm_installer::game_dir::GAME_EXE_FILENAME),
            b"MZ",
        )
        .unwrap();

        let vodka = root.join("VODKA");
        std::fs::create_dir_all(vodka.join(MODS_SUBDIR)).unwrap();
        std::fs::write(vodka.join("vodka.exe"), b"MZ").unwrap();
        std::fs::write(vodka.join(MODS_SUBDIR).join(ASI_FILENAME), b"MZ").unwrap();

        let larp = root.join("Larp");
        std::fs::create_dir_all(larp.join("bin")).unwrap();
        std::fs::write(larp.join("bin").join("larp.exe"), b"MZ").unwrap();

        let hyperport = root.join("Hyperport");
        std::fs::create_dir_all(&hyperport).unwrap();
        std::fs::write(hyperport.join("hyperport.exe"), b"MZ").unwrap();

        let oceandrive = root.join("OceanDrive");
        std::fs::create_dir_all(&oceandrive).unwrap();
        std::fs::write(oceandrive.join("victory.exe"), b"MZ").unwrap();

        let ravana = root.join("Ravana");
        std::fs::create_dir_all(&ravana).unwrap();
        std::fs::write(ravana.join("ravana.exe"), b"MZ").unwrap();

        let candidates = vec![
            vodka.clone(),
            larp.clone(),
            hyperport.clone(),
            oceandrive.clone(),
            ravana.clone(),
        ];
        let tags = compute_candidate_tags(&candidates);
        assert_eq!(
            tags,
            vec![
                "VODKA · Installed",
                "larp",
                "Hyperport",
                "OceanDrive",
                "Ravana",
            ]
        );

        // When default path points at raw game files (no valid host), arriving detected runners
        // automatically pre-fill the top detected host runner folder.
        let (tx, rx) = mpsc::channel();
        let mut st = WizardWindowState {
            hwnd: null_mut(),
            edit_hwnd: null_mut(),
            edit_bg_brush: null_mut(),
            icon_small: null_mut(),
            dpi: 96,
            fonts: FontSet::create(96),
            wizard: WizardState::new_unvalidated(raw_game.clone(), Vec::new()),
            pubkey_override: None,
            force_install: false,
            display_progress: 0.0,
            hits: Vec::new(),
            hovered: None,
            pressed: None,
            focus: None,
            focus_visible: false,
            tracking_mouse: false,
            suppress_edit_change: false,
            launch_after_close: false,
            launch_just_updated: false,
            open_hub_after_close: false,
            candidate_tags: Vec::new(),
            details_copied: false,
            shortcut_summary: String::new(),
            validation_gen: 1,
            validation_pending: true,
            pending_validate_dir: None,
            validation_tx: Some(tx),
            detect_running: true,
            auto_prefill_eligible: true,
            user_edited_path: false,
        };

        // Detect finishes first while initial path is still validating -> waits for initial check.
        st.apply_detected_candidates(candidates.clone(), tags.clone());
        assert_eq!(st.wizard.target_dir, raw_game);
        assert!(rx.try_recv().is_err());

        // Initial validation returns NeedsAttention (raw game files, no host) -> auto-prefills VODKA!
        st.apply_validation_result(1, inspect_folder_for_wizard(&raw_game));
        assert_eq!(st.wizard.target_dir, vodka);
        let (gen_prefill, queued) = rx.try_recv().expect("auto-prefill queued validation");
        assert_eq!(queued, vodka);
        st.apply_validation_result(gen_prefill, inspect_folder_for_wizard(&vodka));
        assert!(matches!(
            st.wizard.validation,
            FolderValidation::Valid {
                has_larp_exe: true,
                ..
            }
        ));

        // Explicit `--target` (`auto_prefill_eligible = false`) is never overwritten.
        let (tx2, rx2) = mpsc::channel();
        let mut explicit = WizardWindowState {
            hwnd: null_mut(),
            edit_hwnd: null_mut(),
            edit_bg_brush: null_mut(),
            icon_small: null_mut(),
            dpi: 96,
            fonts: FontSet::create(96),
            wizard: WizardState::new(Some(raw_game.clone()), Vec::new()),
            pubkey_override: None,
            force_install: false,
            display_progress: 0.0,
            hits: Vec::new(),
            hovered: None,
            pressed: None,
            focus: None,
            focus_visible: false,
            tracking_mouse: false,
            suppress_edit_change: false,
            launch_after_close: false,
            launch_just_updated: false,
            open_hub_after_close: false,
            candidate_tags: Vec::new(),
            details_copied: false,
            shortcut_summary: String::new(),
            validation_gen: 0,
            validation_pending: false,
            pending_validate_dir: None,
            validation_tx: Some(tx2),
            detect_running: true,
            auto_prefill_eligible: false,
            user_edited_path: false,
        };
        explicit.apply_detected_candidates(candidates, tags);
        assert_eq!(explicit.wizard.target_dir, raw_game);
        assert!(rx2.try_recv().is_err());

        let _ = std::fs::remove_dir_all(&root);
    }
}
