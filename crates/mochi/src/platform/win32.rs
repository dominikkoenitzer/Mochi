//! The real Win32 implementation of [`Platform`].
//!
//! Reads are safe to run next to another window manager. Writes are the part
//! that moves windows, and every one of them is a single method here so that
//! `--dry-run` can shadow the lot.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{LazyLock, PoisonError, RwLock};

use anyhow::{Context, Result, anyhow};
use mochi_core::Rect;
use mochi_core::layout::MinSize;

use windows::Win32::Foundation::{
    COLORREF, CloseHandle, E_ACCESSDENIED, ERROR_ACCESS_DENIED, ERROR_INVALID_WINDOW_HANDLE,
    GetLastError, HANDLE, HWND, LPARAM, POINT, RECT, SetLastError, WIN32_ERROR, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAK, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
    DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    DISPLAY_DEVICEW, EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR,
    MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MONITORINFO, MONITORINFOEXW,
    MonitorFromWindow,
};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentProcessId, GetCurrentThreadId, OpenProcess, OpenProcessToken,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::HiDpi::{
    GetDpiForMonitor, GetDpiForWindow, GetSystemMetricsForDpi, MDT_EFFECTIVE_DPI,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON, VK_XBUTTON1, VK_XBUTTON2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BeginDeferWindowPos, BringWindowToTop, DeferWindowPos, EndDeferWindowPos, EnumChildWindows,
    EnumWindows, GA_ROOT, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetAncestor, GetClassNameW,
    GetCursorPos, GetForegroundWindow, GetPropW, GetShellWindow, GetWindow, GetWindowLongPtrW,
    GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, HWND_BOTTOM, HWND_NOTOPMOST, HWND_TOP,
    HWND_TOPMOST, IsIconic, IsWindow, IsWindowVisible, IsZoomed, LWA_ALPHA, MINMAXINFO,
    PostMessageW, SET_WINDOW_POS_FLAGS, SHOW_WINDOW_CMD, SM_CXMAXTRACK, SM_CXMINTRACK,
    SM_CYMAXTRACK, SM_CYMINTRACK, SMTO_ABORTIFHUNG, SMTO_ERRORONEXIT, SW_HIDE, SW_MAXIMIZE,
    SW_MINIMIZE, SW_RESTORE, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, SWP_ASYNCWINDOWPOS,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SendMessageTimeoutW,
    SetCursorPos, SetForegroundWindow, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos,
    ShowWindow, ShowWindowAsync, WM_CLOSE, WM_GETMINMAXINFO, WM_NULL, WindowFromPoint,
};

use super::appview::{self, ViewCloakError};
use super::types::{
    FRAME_HOST, Hwnd, MonitorId, MonitorInfo, NO_TILING, WindowInfo, WindowShape, ex_style,
    logical_min_frame,
};
use super::wide::{file_name, from_wide, to_wide};
use super::{CloakUnsupported, Platform, ShowState, Silent, WindowPlacement, ZOrder};

/// `MONITORINFOF_PRIMARY`, missing from the `windows` crate metadata.
const MONITORINFOF_PRIMARY: u32 = 1;

/// Longest window title Mochi reads. Longer titles are truncated, not rejected.
const TITLE_BUFFER: usize = 512;
/// Longest class name Win32 allows is 256 characters, plus the NUL that
/// `GetClassNameW` always writes: it copies at most `nMaxCount - 1` characters,
/// so a 256 buffer silently truncates a maximum length class name.
const CLASS_BUFFER: usize = 257;
/// `MAX_PATH` is a lie on modern Windows, so use a generous buffer.
const PATH_BUFFER: usize = 1024;
/// How long a window gets to say how small it can go, or that it answers at
/// all, in milliseconds.
///
/// The question runs on the loop's own thread, so a window busy with
/// something else must not be waited on for long; one that misses it is
/// asked again the next time it turns out bigger than its tile.
const MIN_SIZE_TIMEOUT_MS: u32 = 50;

/// Windows this process is not allowed to touch, and the process each one
/// belonged to when it refused.
///
/// UIPI turns down every window call a normal-integrity process makes against
/// a window owned by an elevated one, and it turns it down for good: this is
/// not a matter of timing, and retrying never starts working. Left unrecorded,
/// one such window costs a failed call per animation frame and, far worse,
/// takes the whole `DeferWindowPos` batch down with it, so every other window
/// on the screen loses its atomic move and is dragged along one `SetWindowPos`
/// at a time. A window that answers `E_ACCESSDENIED` once is written down here
/// and left alone from then on.
///
/// The process id is kept because Windows reuses window handles: a refusal
/// must not outlive the window that earned it and fall on whatever is created
/// at the same handle next.
static DENIED: LazyLock<RwLock<HashMap<isize, u32>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Refusals the model has not been told about yet.
///
/// [`DENIED`] answers "may I touch this window", which is all the write paths
/// need. This is the other direction: the daemon drains it and lets go of the
/// windows it names, because they are discovered mid-layout, on a thread that
/// holds no model.
static UNREPORTED: LazyLock<RwLock<Vec<Hwnd>>> = LazyLock::new(|| RwLock::new(Vec::new()));

/// The windows whose program did not answer, for the write calls below.
static SILENT: Silent = Silent::new();

/// Whether the thread behind a window still takes messages.
///
/// Only a timeout is a no. A window that is gone, or one Windows does not let
/// Mochi ask, holds nothing up.
fn answers(h: HWND) -> bool {
    let mut result = 0_usize;
    // SAFETY: WM_NULL carries nothing and does nothing; any handle is tolerated.
    let answered = unsafe {
        SetLastError(WIN32_ERROR(0));
        SendMessageTimeoutW(
            h,
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT,
            MIN_SIZE_TIMEOUT_MS,
            Some(&raw mut result),
        )
    };
    if answered.0 != 0 {
        return true;
    }
    // SAFETY: a plain read of this thread's last error.
    let error = unsafe { GetLastError() };
    error == ERROR_ACCESS_DENIED || error == ERROR_INVALID_WINDOW_HANDLE || !is_window(from_hwnd(h))
}

/// The process that owns a window, or 0 when it has gone.
fn owner_pid(h: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(h, Some(&raw mut pid)) };
    pid
}

/// True when Windows has already refused to let Mochi touch this window.
fn is_denied(h: Hwnd) -> bool {
    let recorded = {
        let denied = DENIED.read().unwrap_or_else(PoisonError::into_inner);
        denied.get(&h.0).copied()
    };
    let Some(pid) = recorded else { return false };
    if pid == owner_pid(hwnd(h)) {
        return true;
    }
    // The handle has been handed to a different process, so the refusal
    // belonged to a window that no longer exists.
    DENIED
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&h.0);
    false
}

/// Writes down a window Windows refused, and says so once.
///
/// Returns `true` when this was the first refusal for that window, which is
/// the only one worth logging: the caller is on the animation thread and would
/// otherwise write the same line sixty times a second.
fn deny(h: Hwnd, call: &str) -> bool {
    let pid = owner_pid(hwnd(h));
    let first = DENIED
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(h.0, pid)
        .is_none();
    if first {
        UNREPORTED
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .push(h);
        tracing::warn!(
            hwnd = %h,
            exe = %file_name(&process_path(pid)),
            call,
            "windows refuses every call against this window because it belongs to an elevated \
             process and mochi does not; leaving it alone from now on"
        );
    }
    first
}

/// True when a Win32 error is UIPI turning the call down.
fn is_access_denied(e: &windows::core::Error) -> bool {
    e.code() == E_ACCESSDENIED
}

/// What one attempt at a `DeferWindowPos` batch came to.
enum Batch {
    /// Applied, atomically, as asked.
    Done,
    /// A window refused the call and is now written down as unreachable. The
    /// batch was abandoned; building it again without that window will work.
    Rebuild,
    /// The batch failed for a reason leaving it out will not fix, so the
    /// placements have to be applied one at a time.
    OneAtATime,
}

/// Talks to the real desktop.
#[derive(Debug, Clone, Copy, Default)]
pub struct Win32Platform;

impl Win32Platform {
    /// Creates the platform. Cheap, holds nothing.
    pub const fn new() -> Self {
        Self
    }

    /// One attempt at a `DeferWindowPos` batch.
    ///
    /// Split out of [`Platform::set_positions`] so that the retry after a
    /// refusal is a bounded loop rather than recursion.
    fn try_batch(&self, placements: &[WindowPlacement]) -> Result<Batch> {
        let mut hdwp = unsafe { BeginDeferWindowPos(placements.len() as i32) }
            .context("BeginDeferWindowPos failed")?;

        for p in placements {
            if !is_window(p.hwnd) {
                tracing::debug!(hwnd = %p.hwnd, "skipping a placement for a dead window");
                continue;
            }
            // A window Windows has already refused is left out before the
            // batch is built. Putting it in would fail the batch and drag
            // every other window on the screen onto the one at a time path.
            if is_denied(p.hwnd) {
                continue;
            }
            let h = hwnd(p.hwnd);
            let target = outer_rect(h, p.rect);
            let (insert_after, z_flags) = z_order_args(p.z);
            match unsafe {
                DeferWindowPos(
                    hdwp,
                    h,
                    insert_after,
                    target.left,
                    target.top,
                    target.width(),
                    target.height(),
                    MOVE_FLAGS | z_flags,
                )
            } {
                Ok(next) => hdwp = next,
                Err(e) => {
                    // Microsoft is explicit about this: "If a call to
                    // DeferWindowPos fails, the application should abandon the
                    // window-positioning operation and not call
                    // EndDeferWindowPos." So the batch is dropped on the floor
                    // rather than ended, which is why there is no cleanup here.
                    if is_access_denied(&e) && deny(p.hwnd, "DeferWindowPos") {
                        // Now that the window is written down, building the
                        // batch again without it gives the rest of the screen
                        // the atomic move it was about to lose.
                        return Ok(Batch::Rebuild);
                    }
                    // Dropping the batch would leave every window in it where
                    // it was, so the rest of the work is finished one window at
                    // a time instead. A half applied layout is bad; a layout
                    // that silently did nothing is worse, because the user
                    // cannot tell it from a hang.
                    tracing::warn!(
                        hwnd = %p.hwnd,
                        error = %e,
                        "DeferWindowPos failed, finishing this layout one window at a time"
                    );
                    return Ok(Batch::OneAtATime);
                }
            }
        }

        unsafe { EndDeferWindowPos(hdwp) }.context("EndDeferWindowPos failed")?;
        Ok(Batch::Done)
    }

    /// Moves windows one call each, with `extra` added to the flags of every call.
    ///
    /// The fallback when a batch has to be abandoned, slower and not atomic,
    /// but it moves the windows it can and reports the ones it cannot instead
    /// of losing the whole layout. Also how a window [`holds_gpu_child`] is
    /// moved, because a batch cannot be posted.
    fn set_positions_individually(
        &self,
        placements: &[WindowPlacement],
        extra: SET_WINDOW_POS_FLAGS,
    ) -> Result<()> {
        let mut failed = 0usize;
        for p in placements {
            if !is_window(p.hwnd) || is_denied(p.hwnd) {
                continue;
            }
            let h = hwnd(p.hwnd);
            let target = outer_rect(h, p.rect);
            let (insert_after, z_flags) = z_order_args(p.z);
            if let Err(e) = unsafe {
                SetWindowPos(
                    h,
                    insert_after,
                    target.left,
                    target.top,
                    target.width(),
                    target.height(),
                    MOVE_FLAGS | z_flags | extra,
                )
            } {
                if is_access_denied(&e) {
                    // Not a failure worth counting: the window is out of reach
                    // and is now written down as such, so no later pass will
                    // spend a call on it.
                    deny(p.hwnd, "SetWindowPos");
                    continue;
                }
                failed += 1;
                tracing::debug!(hwnd = %p.hwnd, error = %e, "SetWindowPos failed");
            }
        }
        if failed == 0 {
            Ok(())
        } else {
            Err(anyhow!(
                "{failed} of {} windows could not be positioned",
                placements.len()
            ))
        }
    }

    /// Moves `placements` in one `DeferWindowPos` batch, falling back to one
    /// call each when the batch cannot be made to work.
    fn batch_positions(&self, placements: &[WindowPlacement]) -> Result<()> {
        if placements.is_empty() {
            return Ok(());
        }
        // Each rebuild follows exactly one window being written down as
        // unreachable, and there are only so many windows in the batch, so
        // this many attempts is a real bound. It is written as a bound rather
        // than argued from the registry staying consistent: this runs on the
        // animation thread, and the cost of the argument being wrong is a
        // daemon that loops until the stack runs out.
        for _ in 0..=placements.len() {
            match self.try_batch(placements) {
                Ok(Batch::Done) => return Ok(()),
                Ok(Batch::Rebuild) => continue,
                Ok(Batch::OneAtATime) => {
                    return self.set_positions_individually(placements, SET_WINDOW_POS_FLAGS(0));
                }
                Err(e) => return Err(e),
            }
        }
        // Every attempt claimed a fresh refusal, which cannot honestly happen
        // more often than there are windows. Something is answering
        // inconsistently; finish the job the slow way rather than spin.
        tracing::warn!(
            count = placements.len(),
            "a batch kept reporting new refusals, finishing it one window at a time"
        );
        self.set_positions_individually(placements, SET_WINDOW_POS_FLAGS(0))
    }
}

/// True for a window of the browser engine, which moves and changes state only
/// on its own thread.
///
/// Its GPU child belongs to another process and nothing ever places it by
/// hand: it depends on Windows carrying it along whenever the window travels
/// to and from the spot minimized windows are parked at. A `SetWindowPos` from
/// another thread runs on that other thread, so it can land in the middle of a
/// minimize or a restore the window is working through, and then the child
/// misses the jump and stays a whole screen away from its window. The window
/// keeps running and shows the same picture from then on, and nothing brings
/// it back. Moves and state changes posted to the window's own thread run one
/// after the other with that transition and never inside it.
///
/// The price is that such a window can land a frame after the windows of the
/// batch beside it. It also means a busy application no longer holds up a move
/// or a minimize. Raising it and changing its topmost state still wait for it.
fn holds_gpu_child(h: HWND) -> bool {
    window_class(h).starts_with(mochi_core::layering::BROWSER_ENGINE_CLASS_PREFIX)
}

/// The error for a cloak the shell and DWM both refused; only a window with no view can never be cloaked.
fn cloak_refused(
    view: ViewCloakError,
    dwm: &dyn std::fmt::Display,
    h: Hwnd,
    cloaked: bool,
) -> anyhow::Error {
    let dwm = format!("DWMWA_CLOAK={cloaked} failed for {h}: {dwm}");
    match view {
        ViewCloakError::NoView => anyhow::Error::new(CloakUnsupported).context(dwm),
        ViewCloakError::Shell(e) => e.context(dwm),
    }
}

/// `ShowWindow`, posted to the window's own thread when [`holds_gpu_child`]
/// says so or its program does not answer.
fn set_show_state(h: HWND, cmd: SHOW_WINDOW_CMD) -> Result<()> {
    if !holds_gpu_child(h) && !SILENT.is_behind(from_hwnd(h)) {
        // Answers with the previous visibility, not with a success flag.
        let _ = unsafe { ShowWindow(h, cmd) };
        return Ok(());
    }
    // Answers whether the call went into the queue, and only a set error says
    // that it did not.
    unsafe { SetLastError(WIN32_ERROR(0)) };
    if unsafe { ShowWindowAsync(h, cmd) }.as_bool() {
        return Ok(());
    }
    let e = windows::core::Error::from_thread();
    if e.code().is_err() {
        Err(anyhow!("ShowWindowAsync failed: {e}"))
    } else {
        Ok(())
    }
}

/// `GetWindowRect`, or an empty rectangle when the window is already gone.
fn window_rect(h: HWND) -> Rect {
    let mut r = RECT::default();
    if unsafe { GetWindowRect(h, &raw mut r) }.is_ok() {
        rect(r)
    } else {
        Rect::default()
    }
}

fn hwnd(h: Hwnd) -> HWND {
    HWND(h.0 as *mut c_void)
}

fn from_hwnd(h: HWND) -> Hwnd {
    Hwnd(h.0 as isize)
}

fn rect(r: RECT) -> Rect {
    Rect::new(r.left, r.top, r.right, r.bottom)
}

/// Whether a mouse button is held down.
///
/// The button itself, not what it does: with left and right swapped in the
/// Windows settings a held one is still a held one.
pub fn is_button_held() -> bool {
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
        .iter()
        // SAFETY: a plain read; the sign bit says that the key is down.
        .any(|button| unsafe { GetAsyncKeyState(i32::from(button.0)) } < 0)
}

/// True when the handle still refers to a live window.
pub fn is_window(h: Hwnd) -> bool {
    !h.is_null() && unsafe { IsWindow(Some(hwnd(h))) }.as_bool()
}

// ---------------------------------------------------------------------------
// reads
// ---------------------------------------------------------------------------

unsafe extern "system" fn collect_monitors(
    monitor: HMONITOR,
    _hdc: HDC,
    _clip: *mut RECT,
    lparam: LPARAM,
) -> windows::core::BOOL {
    // SAFETY: lparam is the Vec we handed to EnumDisplayMonitors below.
    let list = unsafe { &mut *(lparam.0 as *mut Vec<HMONITOR>) };
    list.push(monitor);
    true.into()
}

unsafe extern "system" fn collect_windows(window: HWND, lparam: LPARAM) -> windows::core::BOOL {
    // SAFETY: lparam is the Vec we handed to EnumWindows below.
    let list = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
    list.push(window);
    true.into()
}

/// Enumerates raw monitor handles in the order Windows reports them.
fn monitor_handles() -> Vec<HMONITOR> {
    let mut list: Vec<HMONITOR> = Vec::with_capacity(4);
    let ok = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect_monitors),
            LPARAM(&raw mut list as isize),
        )
    };
    if !ok.as_bool() {
        tracing::warn!("EnumDisplayMonitors reported a failure, monitor list may be short");
    }
    list
}

/// Enumerates raw top-level window handles.
fn window_handles() -> Result<Vec<HWND>> {
    let mut list: Vec<HWND> = Vec::with_capacity(128);
    unsafe { EnumWindows(Some(collect_windows), LPARAM(&raw mut list as isize)) }
        .context("EnumWindows failed")?;
    Ok(list)
}

/// Reads the friendly monitor name, for example `Wide Q80X`.
fn device_description(device_name: &str) -> String {
    let wide = super::wide::to_wide(device_name);
    let mut dd = DISPLAY_DEVICEW {
        cb: size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };
    let ok =
        unsafe { EnumDisplayDevicesW(windows::core::PCWSTR(wide.as_ptr()), 0, &raw mut dd, 0) };
    if ok.as_bool() {
        from_wide(&dd.DeviceString)
    } else {
        String::new()
    }
}

fn monitor_info(monitor: HMONITOR) -> Result<MonitorInfo> {
    let mut info = MONITORINFOEXW {
        monitorInfo: MONITORINFO {
            cbSize: size_of::<MONITORINFOEXW>() as u32,
            ..Default::default()
        },
        ..Default::default()
    };
    let ok = unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast::<MONITORINFO>()) };
    if !ok.as_bool() {
        return Err(anyhow!("GetMonitorInfoW failed for {monitor:?}"));
    }

    let device_name = from_wide(&info.szDevice);
    let mut dpi_x = 96u32;
    let mut dpi_y = 96u32;
    if let Err(e) =
        unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &raw mut dpi_x, &raw mut dpi_y) }
    {
        tracing::debug!(%device_name, error = %e, "GetDpiForMonitor failed, assuming 96");
    }

    Ok(MonitorInfo {
        id: MonitorId(monitor.0 as isize),
        device_description: device_description(&device_name),
        device_name,
        size: rect(info.monitorInfo.rcMonitor),
        work_area: rect(info.monitorInfo.rcWork),
        dpi: dpi_x,
        primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
    })
}

fn window_title(h: HWND) -> String {
    let mut buf = [0u16; TITLE_BUFFER];
    let len = unsafe { GetWindowTextW(h, &mut buf) };
    if len <= 0 {
        String::new()
    } else {
        from_wide(&buf[..(len as usize).min(buf.len())])
    }
}

fn window_class(h: HWND) -> String {
    let mut buf = [0u16; CLASS_BUFFER];
    let len = unsafe { GetClassNameW(h, &mut buf) };
    if len <= 0 {
        String::new()
    } else {
        from_wide(&buf[..(len as usize).min(buf.len())])
    }
}

/// Whether a process runs elevated, or `None` when it will not say.
///
/// Reads the token rather than guessing from what `OpenProcess` allows: a
/// normal process is granted both `PROCESS_QUERY_LIMITED_INFORMATION` and
/// `TOKEN_QUERY` against an elevated one, so a refusal there means something
/// else and an absence of refusal means nothing at all.
pub(super) fn process_is_elevated(pid: u32) -> Option<bool> {
    if pid == 0 {
        return None;
    }
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut token = HANDLE::default();
    let opened = unsafe { OpenProcessToken(process, TOKEN_QUERY, &raw mut token) };
    let _ = unsafe { CloseHandle(process) };
    opened.ok()?;
    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0u32;
    let read = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&raw mut elevation).cast::<c_void>()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &raw mut returned,
        )
    };
    let _ = unsafe { CloseHandle(token) };
    read.ok()?;
    Some(elevation.TokenIsElevated != 0)
}

/// Whether Mochi itself is elevated. Asked once; it cannot change.
pub(super) fn we_are_elevated() -> bool {
    static ELEVATED: LazyLock<bool> =
        LazyLock::new(|| process_is_elevated(unsafe { GetCurrentProcessId() }).unwrap_or(false));
    *ELEVATED
}

/// Full image path of the process that owns a window.
///
/// Empty when the process cannot be opened or its path cannot be read, which
/// is what an anti-cheat or a protected process looks like from here.
///
/// It is NOT empty merely because the process is elevated and Mochi is not.
/// `PROCESS_QUERY_LIMITED_INFORMATION` exists precisely to be granted across
/// that boundary, and it is: measured from a genuinely unelevated process
/// against an elevated one, both `OpenProcess` and `OpenProcessToken` succeed.
/// This comment used to claim the opposite and a check was built on it that
/// silently never fired.
fn process_path(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    let handle = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(h) => h,
        Err(_) => return String::new(),
    };
    let mut buf = [0u16; PATH_BUFFER];
    let mut len = buf.len() as u32;
    let result = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &raw mut len,
        )
    };
    let _ = unsafe { CloseHandle(handle) };
    match result {
        Ok(()) => from_wide(&buf[..(len as usize).min(buf.len())]),
        Err(_) => String::new(),
    }
}

fn dwm_cloaked(h: HWND) -> bool {
    let mut cloaked = 0u32;
    let ok = unsafe {
        DwmGetWindowAttribute(
            h,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast::<c_void>(),
            size_of::<u32>() as u32,
        )
    };
    ok.is_ok() && cloaked != 0
}

/// [`NO_TILING`] as the NUL-terminated wide string `GetPropW` takes.
static NO_TILING_NAME: LazyLock<Vec<u16>> = LazyLock::new(|| to_wide(NO_TILING));

/// Whether the window carries [`NO_TILING`]. Any value but zero counts.
fn marked_no_tiling(h: HWND) -> bool {
    // SAFETY: GetPropW tolerates any handle value, and the name is a
    // NUL-terminated buffer that lives as long as the process.
    !unsafe { GetPropW(h, windows::core::PCWSTR(NO_TILING_NAME.as_ptr())) }
        .0
        .is_null()
}

fn dwm_frame(h: HWND) -> Rect {
    let mut r = RECT::default();
    let ok = unsafe {
        DwmGetWindowAttribute(
            h,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut r).cast::<c_void>(),
            size_of::<RECT>() as u32,
        )
    };
    if ok.is_ok() { rect(r) } else { Rect::default() }
}

/// What [`hosted_child`] carries through `EnumChildWindows`.
struct HostedSearch {
    /// The frame host's own process, which every uninteresting child shares.
    host: u32,
    /// The first child process that is not the host's.
    found: u32,
}

/// The process of the application inside a UWP frame host window.
///
/// The application owns a child window in its own process, so the first child
/// whose process is not the host's is the application itself. `None` when the
/// window has no such child, which is what a frame host with nothing in it
/// looks like while the app is still starting.
fn hosted_process(h: HWND, host: u32) -> Option<u32> {
    let mut search = HostedSearch { host, found: 0 };
    // SAFETY: the callback only reads the HostedSearch this pointer came from,
    // and the enumeration finishes before this function returns.
    let _ = unsafe {
        EnumChildWindows(
            Some(h),
            Some(hosted_child),
            LPARAM(std::ptr::from_mut(&mut search) as isize),
        )
    };
    (search.found != 0).then_some(search.found)
}

unsafe extern "system" fn hosted_child(child: HWND, lparam: LPARAM) -> windows::core::BOOL {
    // SAFETY: lparam is the HostedSearch that hosted_process just handed over.
    let search = unsafe { &mut *(lparam.0 as *mut HostedSearch) };
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(child, Some(&raw mut pid)) };
    if pid != 0 && pid != search.host {
        search.found = pid;
        return false.into();
    }
    true.into()
}

/// The process a window should be reported as, looking past the UWP host.
///
/// `hosted` is only consulted for a frame host window, and only replaces it
/// when it answers with a path: a UWP window whose application cannot be read
/// is still better described by the host than by nothing at all.
fn resolve_process(
    pid: u32,
    path: String,
    hosted: impl FnOnce() -> Option<(u32, String)>,
) -> (u32, String) {
    if file_name(&path).eq_ignore_ascii_case(FRAME_HOST)
        && let Some((app_pid, app_path)) = hosted()
        && !app_path.is_empty()
    {
        return (app_pid, app_path);
    }
    (pid, path)
}

fn read_window(h: HWND) -> WindowInfo {
    let mut host_pid = 0u32;
    unsafe { GetWindowThreadProcessId(h, Some(&raw mut host_pid)) };
    let (pid, path) = resolve_process(host_pid, process_path(host_pid), || {
        hosted_process(h, host_pid).map(|app| (app, process_path(app)))
    });

    let mut r = RECT::default();
    let window_rect = if unsafe { GetWindowRect(h, &raw mut r) }.is_ok() {
        rect(r)
    } else {
        Rect::default()
    };

    let owner = unsafe { GetWindow(h, GW_OWNER) }.ok().map(from_hwnd);
    let monitor = {
        let m = unsafe { MonitorFromWindow(h, MONITOR_DEFAULTTONULL) };
        if m.is_invalid() {
            None
        } else {
            Some(MonitorId(m.0 as isize))
        }
    };

    WindowInfo {
        hwnd: from_hwnd(h),
        title: window_title(h),
        class: window_class(h),
        exe: file_name(&path).to_owned(),
        path,
        pid,
        style: unsafe { GetWindowLongPtrW(h, GWL_STYLE) } as u32,
        ex_style: unsafe { GetWindowLongPtrW(h, GWL_EXSTYLE) } as u32,
        rect: window_rect,
        frame: dwm_frame(h),
        cloaked: dwm_cloaked(h),
        visible: unsafe { IsWindowVisible(h) }.as_bool(),
        minimized: unsafe { IsIconic(h) }.as_bool(),
        maximized: unsafe { IsZoomed(h) }.as_bool(),
        owner,
        monitor,
        reachable: !is_denied(from_hwnd(h)),
        no_tiling: marked_no_tiling(h),
    }
}

// ---------------------------------------------------------------------------
// writes
// ---------------------------------------------------------------------------

/// Converts a target frame rectangle into the rectangle `SetWindowPos` wants.
///
/// Since Vista a window rect is bigger than what the user sees: the resize grip
/// is drawn outside the visible frame. Tiling against the window rect leaves
/// visible gaps, so Mochi tiles against `DWMWA_EXTENDED_FRAME_BOUNDS` and adds
/// the difference back here.
pub fn compensate_invisible_border(window_rect: Rect, frame: Rect, target: Rect) -> Rect {
    if frame.width() <= 0 || frame.height() <= 0 || window_rect.width() <= 0 {
        return target;
    }
    Rect::new(
        target.left - (frame.left - window_rect.left),
        target.top - (frame.top - window_rect.top),
        target.right + (window_rect.right - frame.right),
        target.bottom + (window_rect.bottom - frame.bottom),
    )
}

/// The frame a minimized window will have once it is back. While minimized it
/// reports its invisible border at the sides but none below, so the one at the
/// side stands in for the one it gets back.
fn restored_frame(window_rect: Rect, frame: Rect) -> Rect {
    if frame.width() <= 0 || frame.height() <= 0 {
        return frame;
    }
    Rect::new(
        frame.left,
        frame.top,
        frame.right,
        window_rect.bottom - (frame.left - window_rect.left),
    )
}

/// One look at what [`outer_rect`] measures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Look {
    window: Rect,
    frame: Rect,
    iconic: bool,
}

/// How many more looks a window gets to hold still before it goes by its target
/// alone, which is a border's width off until the next move.
const LOOKS_TO_SETTLE: usize = 7;

/// The rectangle `SetWindowPos` wants to show `h` at `target`. A posted move can
/// be measured here while the window is minimized and land after its restore.
fn outer_rect(h: HWND, target: Rect) -> Rect {
    outer_rect_from(
        || Look {
            window: window_rect(h),
            frame: dwm_frame(h),
            iconic: unsafe { IsIconic(h) }.as_bool(),
        },
        target,
    )
}

/// A restore posted to the window's own thread can land between two reads, and
/// the parked rectangle read with a frame from its real place makes a border a
/// whole screen wide. So two looks in a row have to agree.
fn outer_rect_from(mut look: impl FnMut() -> Look, target: Rect) -> Rect {
    let mut last = look();
    for _ in 0..LOOKS_TO_SETTLE {
        let now = look();
        if now == last {
            return outer_rect_at(now, target);
        }
        last = now;
    }
    target
}

fn outer_rect_at(look: Look, target: Rect) -> Rect {
    let frame = if look.iconic {
        restored_frame(look.window, look.frame)
    } else {
        look.frame
    };
    compensate_invisible_border(look.window, frame, target)
}

fn z_order_args(z: ZOrder) -> (Option<HWND>, SET_WINDOW_POS_FLAGS) {
    match z {
        ZOrder::Keep => (None, SWP_NOZORDER),
        ZOrder::Top => (Some(HWND_TOP), SET_WINDOW_POS_FLAGS(0)),
        ZOrder::Bottom => (Some(HWND_BOTTOM), SET_WINDOW_POS_FLAGS(0)),
        ZOrder::TopMost => (Some(HWND_TOPMOST), SET_WINDOW_POS_FLAGS(0)),
        ZOrder::NoTopMost => (Some(HWND_NOTOPMOST), SET_WINDOW_POS_FLAGS(0)),
    }
}

/// Flags shared by every Mochi move: never steal focus, never repaint twice.
/// Flags shared by the batched and the one at a time move paths.
///
/// `SWP_NOSENDCHANGING` is deliberately absent: `DeferWindowPos` rejects it
/// with `ERROR_INVALID_PARAMETER`, which would push every layout onto the slow
/// path.
///
/// `SWP_FRAMECHANGED` is on EVERY move, including the frames partway through
/// an animation, and that is deliberate. Dropping it from the frames in
/// flight is an obvious saving - it makes the window recalculate its whole
/// non-client area and repaint it, and `SetWindowPos` blocks on the
/// application while that happens - but tried against the real desktop on
/// 2026-09-21 it left browser engine windows sitting in the right tile having
/// never painted anything. Do not take it out again without a way to prove,
/// on a real browser window, that the window still draws.
const MOVE_FLAGS: SET_WINDOW_POS_FLAGS =
    SET_WINDOW_POS_FLAGS(SWP_NOACTIVATE.0 | SWP_FRAMECHANGED.0);

/// Whether `h` has taken its monitor over, the way a game or a video in F11
/// does. The desktop and the shell's own surfaces cover a monitor too and are
/// not counted.
fn covers_its_monitor(h: HWND) -> bool {
    let mut r = RECT::default();
    // SAFETY: GetWindowRect fails cleanly for a handle that is not a window.
    if unsafe { GetWindowRect(h, &raw mut r) }.is_err() {
        return false;
    }
    // SAFETY: MonitorFromWindow answers null for a handle that is not a window.
    let monitor = unsafe { MonitorFromWindow(h, MONITOR_DEFAULTTONULL) };
    if monitor.is_invalid() {
        return false;
    }
    let Ok(info) = monitor_info(monitor) else {
        return false;
    };
    let shape = WindowShape {
        style: unsafe { GetWindowLongPtrW(h, GWL_STYLE) } as u32,
        rect: rect(r),
    };
    let class = window_class(h);
    super::is_fullscreen(shape, info.size, None)
        && !super::types::SHELL_CLASSES
            .iter()
            .any(|c| c.eq_ignore_ascii_case(&class))
}

/// Whether two windows are on the same monitor. A minimized window counts
/// where it was before it was minimized.
fn on_one_monitor(a: HWND, b: HWND) -> bool {
    // SAFETY: MonitorFromWindow answers the nearest monitor for any handle.
    let (first, second) = unsafe {
        (
            MonitorFromWindow(a, MONITOR_DEFAULTTONEAREST),
            MonitorFromWindow(b, MONITOR_DEFAULTTONEAREST),
        )
    };
    first == second
}

/// Whether [`take_foreground`] also pulls the window to the top of the z-order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Raise {
    Yes,
    No,
}

/// Hands the keyboard to `target`, thread-input dance included.
///
/// Windows only lets the foreground thread give focus away. Attaching our input
/// queue to both the outgoing and the incoming thread borrows that right for the
/// duration of the call. Returns whether `SetForegroundWindow` accepted it.
///
/// A refused focus is still raised, so the window at least comes into view,
/// except over a window that covers its monitor. There the raise put the
/// target over a running game while the game kept the keyboard: an elevated
/// game refuses the attach, so the focus is refused, and the raise alone drew
/// a browser window over it.
///
/// A program that does not answer is not attached to: its input queue would
/// become Mochi's, and Mochi would hang with it.
fn take_foreground(target: HWND, raise: Raise) -> bool {
    let current = unsafe { GetCurrentThreadId() };
    let target_thread = unsafe { GetWindowThreadProcessId(target, None) };
    let foreground = unsafe { GetForegroundWindow() };
    let foreground_thread = if foreground.is_invalid() {
        0
    } else {
        unsafe { GetWindowThreadProcessId(foreground, None) }
    };
    // Only a window that would come up on the fullscreen window's own monitor
    // could cover it; one on another monitor is raised as before.
    let over_fullscreen = !foreground.is_invalid()
        && foreground != target
        && covers_its_monitor(foreground)
        && on_one_monitor(foreground, target);

    let target_answers = !SILENT.contains(from_hwnd(target));
    let attached_foreground = foreground_thread != 0
        && foreground_thread != current
        && !SILENT.contains(from_hwnd(foreground))
        && unsafe { AttachThreadInput(current, foreground_thread, true) }.as_bool();
    let attached_target = target_thread != 0
        && target_thread != current
        && target_thread != foreground_thread
        && target_answers
        && unsafe { AttachThreadInput(current, target_thread, true) }.as_bool();

    // Over a fullscreen window nothing is restored or raised before the focus
    // is accepted: a restore alone puts the window on screen in front.
    if raise == Raise::Yes && !over_fullscreen && unsafe { IsIconic(target) }.as_bool() {
        let _ = set_show_state(target, SW_RESTORE);
    }
    let ok = unsafe { SetForegroundWindow(target) }.as_bool();
    if raise == Raise::Yes && over_fullscreen && ok && unsafe { IsIconic(target) }.as_bool() {
        let _ = set_show_state(target, SW_RESTORE);
    }
    if raise == Raise::Yes && (ok || !over_fullscreen) {
        if target_answers {
            let _ = unsafe { BringWindowToTop(target) };
        } else {
            let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
            let _ = unsafe { SetWindowPos(target, Some(HWND_TOP), 0, 0, 0, 0, flags) };
        }
    }

    if attached_target {
        let _ = unsafe { AttachThreadInput(current, target_thread, false) };
    }
    if attached_foreground {
        let _ = unsafe { AttachThreadInput(current, foreground_thread, false) };
    }
    ok
}

impl Platform for Win32Platform {
    fn name(&self) -> &'static str {
        "win32"
    }

    fn monitors(&self) -> Result<Vec<MonitorInfo>> {
        let mut out = Vec::new();
        for m in monitor_handles() {
            match monitor_info(m) {
                Ok(info) => out.push(info),
                Err(e) => tracing::warn!(error = %e, "skipping a monitor"),
            }
        }
        Ok(out)
    }

    fn windows(&self) -> Result<Vec<WindowInfo>> {
        let handles = window_handles()?;
        let mut out = Vec::with_capacity(handles.len());
        for h in handles {
            out.push(read_window(h));
        }
        Ok(out)
    }

    fn window_info(&self, h: Hwnd) -> Result<WindowInfo> {
        if !is_window(h) {
            return Err(anyhow!("{h} is not a window"));
        }
        Ok(read_window(hwnd(h)))
    }

    fn foreground_window(&self) -> Option<Hwnd> {
        let h = unsafe { GetForegroundWindow() };
        if h.is_invalid() {
            None
        } else {
            Some(from_hwnd(h))
        }
    }

    fn window_at(&self, x: i32, y: i32) -> Option<Hwnd> {
        let h = unsafe { WindowFromPoint(POINT { x, y }) };
        if h.is_invalid() {
            return None;
        }
        let root = unsafe { GetAncestor(h, GA_ROOT) };
        if root.is_invalid() {
            Some(from_hwnd(h))
        } else {
            Some(from_hwnd(root))
        }
    }

    fn cursor_position(&self) -> Result<(i32, i32)> {
        let mut p = POINT::default();
        unsafe { GetCursorPos(&raw mut p) }.context("GetCursorPos failed")?;
        Ok((p.x, p.y))
    }

    fn is_button_held(&self) -> bool {
        is_button_held()
    }

    fn is_maximized(&self, h: Hwnd) -> bool {
        // SAFETY: IsZoomed tolerates any handle value and answers false for one
        // that is not a window.
        unsafe { IsZoomed(hwnd(h)) }.as_bool()
    }

    fn window_shape(&self, h: Hwnd) -> Option<WindowShape> {
        let handle = hwnd(h);
        let mut r = RECT::default();
        // SAFETY: GetWindowRect fails cleanly for a handle that is not a
        // window, and GetWindowLongPtrW answers 0 for one.
        unsafe { GetWindowRect(handle, &raw mut r) }.ok()?;
        Some(WindowShape {
            style: unsafe { GetWindowLongPtrW(handle, GWL_STYLE) } as u32,
            rect: rect(r),
        })
    }

    fn visible_frame(&self, h: Hwnd) -> Option<Rect> {
        let handle = hwnd(h);
        // SAFETY: IsWindow tolerates any handle value.
        if !unsafe { IsWindow(Some(handle)) }.as_bool() {
            return None;
        }
        let frame = dwm_frame(handle);
        if frame.width() > 0 && frame.height() > 0 {
            return Some(frame);
        }
        Some(window_rect(handle))
    }

    fn min_size(&self, h: Hwnd) -> Option<MinSize> {
        let handle = hwnd(h);
        // SAFETY: tolerates any handle value; a window that is already gone
        // reads as 0, which counts as 96 DPI.
        let window_dpi = unsafe { GetDpiForWindow(handle) };
        let metric_dpi = if window_dpi == 0 { 96 } else { window_dpi };
        // Filled in the way Windows fills it in before it asks, in the
        // window's own DPI: many applications only adjust what they find, and
        // one that keeps the system's minimum, or clamps the minimum to the
        // maximum, answers nothing useful to a structure of zeros.
        // SAFETY: plain metric reads.
        let metric = |index| unsafe { GetSystemMetricsForDpi(index, metric_dpi) };
        let max = POINT {
            x: metric(SM_CXMAXTRACK),
            y: metric(SM_CYMAXTRACK),
        };
        let mut info = MINMAXINFO {
            ptMaxSize: max,
            ptMaxTrackSize: max,
            ptMinTrackSize: POINT {
                x: metric(SM_CXMINTRACK),
                y: metric(SM_CYMINTRACK),
            },
            ..MINMAXINFO::default()
        };
        let mut result = 0_usize;
        // SAFETY: user32 marshals WM_GETMINMAXINFO's structure across a
        // process boundary itself, in both directions, so a pointer into this
        // frame is what the message takes even for another process's window.
        // The call has returned, answered or timed out, before `info` is read
        // or goes out of scope. A hung window is given up on at once.
        let answered = unsafe {
            SendMessageTimeoutW(
                handle,
                WM_GETMINMAXINFO,
                WPARAM(0),
                LPARAM((&raw mut info) as isize),
                SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT,
                MIN_SIZE_TIMEOUT_MS,
                Some(&raw mut result),
            )
        };
        if answered.0 == 0 {
            return None;
        }
        // SAFETY: tolerates any handle value.
        let monitor = unsafe { MonitorFromWindow(handle, MONITOR_DEFAULTTONEAREST) };
        let (mut dpi_x, mut dpi_y) = (window_dpi, window_dpi);
        // SAFETY: the monitor handle came from MonitorFromWindow just now.
        if unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &raw mut dpi_x, &raw mut dpi_y) }
            .is_err()
        {
            dpi_x = window_dpi;
        }
        let window = window_rect(handle);
        let frame = dwm_frame(handle);
        let border = if frame.width() > 0 && frame.height() > 0 {
            (
                window.width() - frame.width(),
                window.height() - frame.height(),
            )
        } else {
            (0, 0)
        };
        let track = info.ptMinTrackSize;
        logical_min_frame((track.x, track.y), window_dpi, border, dpi_x)
    }

    fn outranks_us(&self, h: Hwnd) -> bool {
        if we_are_elevated() {
            return false;
        }
        process_is_elevated(owner_pid(hwnd(h))).unwrap_or(false)
    }

    fn is_elevated(&self) -> bool {
        we_are_elevated()
    }

    fn is_on_screen(&self, h: Hwnd) -> bool {
        let handle = hwnd(h);
        // SAFETY: IsWindow and IsWindowVisible tolerate any handle value.
        if !unsafe { IsWindow(Some(handle)) }.as_bool() {
            // Gone, not hidden. The destroy path owns this.
            return true;
        }
        unsafe { IsWindowVisible(handle) }.as_bool() && !dwm_cloaked(handle)
    }

    fn is_minimized(&self, h: Hwnd) -> bool {
        // SAFETY: IsIconic tolerates any handle value.
        unsafe { IsIconic(hwnd(h)) }.as_bool()
    }

    fn no_tiling(&self, h: Hwnd) -> bool {
        marked_no_tiling(hwnd(h))
    }

    fn take_unreachable(&self) -> Vec<Hwnd> {
        std::mem::take(&mut *UNREPORTED.write().unwrap_or_else(PoisonError::into_inner))
    }

    fn ask(&self, windows: &[Hwnd]) {
        // One frozen thread is waited for once, however many windows it has.
        let mut silent_threads = Vec::new();
        SILENT.ask(windows, |h| {
            // SAFETY: tolerates any handle value, a dead one reads as 0.
            let thread = unsafe { GetWindowThreadProcessId(hwnd(h), None) };
            if silent_threads.contains(&thread) {
                return false;
            }
            let answered = answers(hwnd(h));
            if !answered {
                silent_threads.push(thread);
            }
            answered
        });
    }

    fn is_silent(&self, h: Hwnd) -> bool {
        SILENT.contains(h)
    }

    fn is_behind(&self, h: Hwnd) -> bool {
        SILENT.is_behind(h)
    }

    fn set_positions(&self, placements: &[WindowPlacement]) -> Result<()> {
        let (posted, batched): (Vec<WindowPlacement>, Vec<WindowPlacement>) = placements
            .iter()
            .copied()
            .partition(|p| SILENT.is_behind(p.hwnd) || holds_gpu_child(hwnd(p.hwnd)));
        // Posted first: those return at once, while the batch blocks on every
        // application in it.
        let moved = self.set_positions_individually(&posted, SWP_ASYNCWINDOWPOS);
        self.batch_positions(&batched).and(moved)
    }

    fn set_cloaked(&self, h: Hwnd, cloaked: bool) -> Result<()> {
        // The shell cloaks any window it tracks, whichever process owns it.
        let view = match appview::set_cloak(hwnd(h), cloaked) {
            Ok(()) => return Ok(()),
            Err(e @ ViewCloakError::NoView) => {
                tracing::debug!(hwnd = %h, error = %e, "falling back to DWM cloaking");
                e
            }
            Err(e) => {
                tracing::warn!(hwnd = %h, error = %e, "falling back to DWM cloaking");
                e
            }
        };
        // DWM only cloaks windows of the calling process, so this covers
        // Mochi's own windows and nothing else.
        let value: i32 = i32::from(cloaked);
        let dwm = unsafe {
            DwmSetWindowAttribute(
                hwnd(h),
                DWMWA_CLOAK,
                (&raw const value).cast::<c_void>(),
                size_of::<i32>() as u32,
            )
        };
        dwm.map_err(|e| cloak_refused(view, &e, h, cloaked))
    }

    fn show(&self, h: Hwnd, state: ShowState) -> Result<()> {
        let cmd = match state {
            ShowState::Restore => SW_RESTORE,
            ShowState::Minimize => SW_MINIMIZE,
            ShowState::MinimizeNoActivate => SW_SHOWMINNOACTIVE,
            ShowState::Maximize => SW_MAXIMIZE,
            ShowState::RestoreNoActivate | ShowState::ShowNoActivate => SW_SHOWNOACTIVATE,
            ShowState::Hide => SW_HIDE,
        };
        // Windows carries a child along only in and out of minimized or
        // maximized. Hiding and showing are not that, and whoever reads the
        // window next has to find it as it was told to be.
        let posted = !matches!(state, ShowState::ShowNoActivate | ShowState::Hide);
        if posted || SILENT.is_behind(h) {
            return set_show_state(hwnd(h), cmd);
        }
        let _ = unsafe { ShowWindow(hwnd(h), cmd) };
        Ok(())
    }

    fn focus(&self, h: Hwnd) -> Result<()> {
        if !is_window(h) {
            return Err(anyhow!("{h} is not a window"));
        }
        if take_foreground(hwnd(h), Raise::Yes) {
            Ok(())
        } else {
            Err(anyhow!("SetForegroundWindow refused to focus {h}"))
        }
    }

    fn focus_desktop(&self) -> Result<()> {
        let shell = unsafe { GetShellWindow() };
        if shell.is_invalid() {
            return Err(anyhow!("there is no shell window to hand the keyboard to"));
        }
        self.ask(&[from_hwnd(shell)]);
        // Not raised. The desktop belongs underneath everything, and asking for
        // it to be brought to the top is the one thing here that could put it
        // over the windows still visible on the other screen.
        if take_foreground(shell, Raise::No) {
            Ok(())
        } else {
            Err(anyhow!("SetForegroundWindow refused to focus the desktop"))
        }
    }

    fn close(&self, h: Hwnd) -> Result<()> {
        unsafe { PostMessageW(Some(hwnd(h)), WM_CLOSE, WPARAM(0), LPARAM(0)) }
            .with_context(|| format!("WM_CLOSE to {h} failed"))
    }

    fn set_transparency(&self, h: Hwnd, alpha: Option<u8>) -> Result<()> {
        // Nothing to clear and nothing that can be faded: a window out of
        // reach never became translucent in the first place, and the manager
        // would otherwise retry it on every focus change for ever.
        if is_denied(h) {
            return Ok(());
        }
        let target = hwnd(h);
        let current = unsafe { GetWindowLongPtrW(target, GWL_EXSTYLE) } as u32;
        if SILENT.contains(h) {
            let layered = current & ex_style::WS_EX_LAYERED != 0;
            if layered {
                // Does not wait, unlike a change of the style.
                unsafe {
                    SetLayeredWindowAttributes(
                        target,
                        COLORREF(0),
                        alpha.unwrap_or(u8::MAX),
                        LWA_ALPHA,
                    )
                }
                .with_context(|| format!("SetLayeredWindowAttributes failed for {h}"))?;
            }
            return if layered == alpha.is_some() {
                Ok(())
            } else {
                Err(anyhow!(
                    "the program behind {h} does not answer, its layered style stays"
                ))
            };
        }
        match alpha {
            Some(a) => {
                if current & ex_style::WS_EX_LAYERED == 0 {
                    unsafe {
                        SetWindowLongPtrW(
                            target,
                            GWL_EXSTYLE,
                            (current | ex_style::WS_EX_LAYERED) as isize,
                        )
                    };
                }
                match unsafe { SetLayeredWindowAttributes(target, COLORREF(0), a, LWA_ALPHA) } {
                    Ok(()) => Ok(()),
                    Err(e) if is_access_denied(&e) => {
                        deny(h, "SetLayeredWindowAttributes");
                        Ok(())
                    }
                    Err(e) => {
                        Err(e).with_context(|| format!("SetLayeredWindowAttributes failed for {h}"))
                    }
                }
            }
            None => {
                if current & ex_style::WS_EX_LAYERED != 0 {
                    // Go fully opaque first, otherwise the window can flash.
                    let _ =
                        unsafe { SetLayeredWindowAttributes(target, COLORREF(0), 255, LWA_ALPHA) };
                    unsafe {
                        SetWindowLongPtrW(
                            target,
                            GWL_EXSTYLE,
                            (current & !ex_style::WS_EX_LAYERED) as isize,
                        )
                    };
                }
                Ok(())
            }
        }
    }

    fn set_topmost(&self, h: Hwnd, topmost: bool) -> Result<()> {
        let insert_after = if topmost {
            HWND_TOPMOST
        } else {
            HWND_NOTOPMOST
        };
        let mut flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        if SILENT.contains(h) {
            flags |= SWP_ASYNCWINDOWPOS;
        }
        unsafe { SetWindowPos(hwnd(h), Some(insert_after), 0, 0, 0, 0, flags) }
            .with_context(|| format!("SetWindowPos topmost={topmost} failed for {h}"))
    }

    fn set_cursor_position(&self, x: i32, y: i32) -> Result<()> {
        unsafe { SetCursorPos(x, y) }.context("SetCursorPos failed")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn a_window_the_shell_has_no_view_for_cannot_be_cloaked() {
        let e = cloak_refused(ViewCloakError::NoView, &"access denied", Hwnd(7), true);
        assert!(e.downcast_ref::<CloakUnsupported>().is_some());
    }

    #[test]
    fn a_shell_that_failed_leaves_the_window_cloakable_later() {
        let shell = ViewCloakError::Shell(anyhow!("SetCloak(false) failed: 0x800706BA"));
        let e = cloak_refused(shell, &"access denied", Hwnd(7), false);
        assert!(
            e.downcast_ref::<CloakUnsupported>().is_none(),
            "a passing shell failure was taken for a window nothing can cloak"
        );
        assert!(format!("{e:#}").contains("SetCloak(false) failed"), "{e:#}");
    }

    #[test]
    fn an_ordinary_window_is_its_own_process() {
        let asked = Cell::new(false);
        let (pid, path) =
            resolve_process(42, r"C:\Program Files\Editor\Editor.exe".to_owned(), || {
                asked.set(true);
                None
            });
        assert_eq!(pid, 42);
        assert_eq!(path, r"C:\Program Files\Editor\Editor.exe");
        assert!(
            !asked.get(),
            "only a frame host window is worth a child walk"
        );
    }

    #[test]
    fn a_uwp_window_is_the_application_inside_the_host() {
        let host = format!(r"C:\Windows\System32\{FRAME_HOST}");
        let (pid, path) = resolve_process(42, host, || {
            Some((
                77,
                r"C:\Program Files\WindowsApps\CalculatorApp.exe".to_owned(),
            ))
        });
        assert_eq!(pid, 77);
        assert_eq!(file_name(&path), "CalculatorApp.exe");
    }

    #[test]
    fn a_host_with_nothing_in_it_stays_the_host() {
        let host = format!(r"C:\Windows\System32\{FRAME_HOST}");
        let (pid, path) = resolve_process(42, host.clone(), || None);
        assert_eq!(pid, 42);
        assert_eq!(path, host);

        // A child whose process cannot be opened reads as an empty path, and
        // that is worse than naming the host.
        let (pid, path) = resolve_process(42, host.clone(), || Some((77, String::new())));
        assert_eq!(pid, 42);
        assert_eq!(path, host);
    }

    #[test]
    fn border_compensation_grows_the_target_by_the_invisible_frame() {
        // A typical browser window: 7px of invisible border left, right and
        // bottom.
        let window_rect = Rect::new(-7, 0, 1287, 807);
        let frame = Rect::new(0, 0, 1280, 800);
        let target = Rect::new(100, 100, 1100, 900);
        assert_eq!(
            compensate_invisible_border(window_rect, frame, target),
            Rect::new(93, 100, 1107, 907)
        );
    }

    #[test]
    fn border_compensation_is_a_no_op_without_a_dwm_frame() {
        let target = Rect::new(10, 10, 110, 110);
        assert_eq!(
            compensate_invisible_border(Rect::new(0, 0, 100, 100), Rect::default(), target),
            target
        );
    }

    #[test]
    fn a_minimized_window_is_measured_with_the_border_it_gets_back() {
        let window_rect = Rect::new(-32000, -32000, -31840, -31972);
        let frame = Rect::new(-31993, -32000, -31847, -31972);
        let target = Rect::new(140, 120, 760, 620);
        assert_eq!(
            compensate_invisible_border(window_rect, restored_frame(window_rect, frame), target),
            Rect::new(133, 120, 767, 627)
        );
    }

    #[test]
    fn a_minimized_window_without_a_dwm_frame_stays_without_one() {
        assert_eq!(
            restored_frame(Rect::new(0, 0, 100, 100), Rect::default()),
            Rect::default()
        );
    }

    #[test]
    fn a_restore_landing_between_two_reads_is_not_measured() {
        let parked = Rect::new(-32000, -32000, -31840, -31972);
        let window = Rect::new(133, 120, 767, 627);
        let frame = Rect::new(140, 120, 760, 620);
        let mut looks = [
            Look {
                window: parked,
                frame,
                iconic: false,
            },
            Look {
                window,
                frame,
                iconic: false,
            },
            Look {
                window,
                frame,
                iconic: false,
            },
        ]
        .into_iter();
        let outer = outer_rect_from(
            || looks.next().expect("looked more often than it had to"),
            frame,
        );
        assert_eq!(outer, window);
    }

    #[test]
    fn a_window_that_never_holds_still_goes_by_its_target() {
        let target = Rect::new(140, 120, 760, 620);
        let mut step = 0;
        let outer = outer_rect_from(
            || {
                step += 1;
                Look {
                    window: Rect::new(step, 0, step + 100, 100),
                    frame: Rect::new(step + 7, 0, step + 93, 93),
                    iconic: false,
                }
            },
            target,
        );
        assert_eq!(outer, target);
    }

    #[test]
    fn enumerating_this_desktop_finds_monitors_and_windows() {
        let p = Win32Platform::new();
        let monitors = p.monitors().unwrap();
        assert!(!monitors.is_empty(), "a desktop has at least one monitor");
        for m in &monitors {
            assert!(m.size.width() > 0 && m.size.height() > 0);
            assert!(m.dpi >= 96);
            assert!(m.device_name.starts_with(r"\\.\DISPLAY"));
        }
        assert!(
            p.windows().unwrap().len() > 1,
            "a running desktop has windows"
        );
    }

    #[test]
    fn a_dead_handle_is_not_a_window() {
        assert!(!is_window(Hwnd::NULL));
        assert!(!is_window(Hwnd(0x7fff_ffff)));
    }

    /// A top-level window of this test's own, created without `WS_VISIBLE`,
    /// so it never reaches the screen and never takes the focus.
    struct HiddenWindow(HWND);

    impl HiddenWindow {
        fn new() -> Self {
            use windows::Win32::UI::WindowsAndMessaging::{
                CreateWindowExW, WINDOW_EX_STYLE, WS_OVERLAPPED,
            };
            let class = to_wide("STATIC");
            let title = to_wide("no tiling test");
            // SAFETY: both strings are NUL-terminated and outlive the call.
            let h = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    windows::core::PCWSTR(class.as_ptr()),
                    windows::core::PCWSTR(title.as_ptr()),
                    WS_OVERLAPPED,
                    0,
                    0,
                    400,
                    300,
                    None,
                    None,
                    None,
                    None,
                )
            }
            .expect("a hidden window of our own");
            Self(h)
        }

        fn mark(&self, value: usize) {
            use windows::Win32::UI::WindowsAndMessaging::SetPropW;
            // SAFETY: the window is ours and alive; the name is NUL-terminated.
            unsafe {
                SetPropW(
                    self.0,
                    windows::core::PCWSTR(NO_TILING_NAME.as_ptr()),
                    Some(HANDLE(value as *mut c_void)),
                )
            }
            .expect("SetPropW");
        }

        fn unmark(&self) {
            use windows::Win32::UI::WindowsAndMessaging::RemovePropW;
            // SAFETY: as in `mark`.
            unsafe { RemovePropW(self.0, windows::core::PCWSTR(NO_TILING_NAME.as_ptr())) }
                .expect("RemovePropW");
        }
    }

    impl Drop for HiddenWindow {
        fn drop(&mut self) {
            use windows::Win32::UI::WindowsAndMessaging::DestroyWindow;
            // SAFETY: the window was created on this thread and is destroyed once.
            let _ = unsafe { DestroyWindow(self.0) };
        }
    }

    #[test]
    fn the_no_tiling_marker_is_read_from_the_window() {
        let p = Win32Platform::new();
        let window = HiddenWindow::new();
        let h = from_hwnd(window.0);
        assert!(!p.no_tiling(h), "a window nobody marked");
        assert!(!p.window_info(h).unwrap().no_tiling);
        assert!(
            !p.window_info(h).unwrap().visible,
            "the test window is on screen"
        );

        window.mark(1);
        assert!(p.no_tiling(h), "the marker was set and not seen");
        assert!(p.window_info(h).unwrap().no_tiling);

        window.unmark();
        assert!(!p.no_tiling(h), "the marker was removed and still seen");
        assert!(!p.window_info(h).unwrap().no_tiling);
    }

    #[test]
    fn a_window_beside_a_marked_one_is_not_marked() {
        let p = Win32Platform::new();
        let marked = HiddenWindow::new();
        let plain = HiddenWindow::new();
        marked.mark(1);
        assert!(p.no_tiling(from_hwnd(marked.0)));
        assert!(!p.no_tiling(from_hwnd(plain.0)));
    }

    #[test]
    fn a_dead_handle_carries_no_marker() {
        let p = Win32Platform::new();
        let window = HiddenWindow::new();
        window.mark(1);
        let h = from_hwnd(window.0);
        drop(window);
        assert!(!p.no_tiling(h));
        assert!(!p.no_tiling(Hwnd::NULL));
    }

    #[test]
    fn a_window_nothing_has_refused_is_reachable() {
        // The registry is keyed by handle and process, so a handle nothing has
        // ever refused must not be reported as out of reach, including the
        // dead ones, whose owning process reads back as zero.
        assert!(!is_denied(Hwnd::NULL));
        assert!(!is_denied(Hwnd(0x7fff_ffff)));
    }
}
