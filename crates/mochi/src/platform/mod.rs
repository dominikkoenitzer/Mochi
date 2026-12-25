//! Everything that touches Win32.
//!
//! All write operations go through the [`Platform`] trait so that they can be
//! swapped for a logger with `--dry-run`, and so the tiling logic in
//! `mochi-core` can be exercised without a desktop.

use std::collections::BTreeMap;
use std::sync::{PoisonError, RwLock};

use anyhow::Result;
use mochi_core::Rect;
use mochi_core::layout::MinSize;

pub mod dpi;
pub mod types;
pub mod user;
pub mod wide;

mod appview;
mod dry_run;
mod simulated;
mod win32;

pub use appview::disconnect as disconnect_shell;
pub use dry_run::DryRunPlatform;
pub use simulated::SimulatedMonitors;
pub use types::{
    FRAME_HOST, Hwnd, MonitorInfo, NO_TILING, Unmanageable, WindowInfo, WindowShape, is_frame_host,
    is_fullscreen, is_manageable, is_manageable_with,
};
pub use win32::{Win32Platform, is_button_held};

/// Nothing on this system can cloak this window: the shell has no view for it
/// and DWM only cloaks windows of the calling process.
///
/// The window manager hides such a window instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CloakUnsupported;

impl std::fmt::Display for CloakUnsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("this window cannot be cloaked")
    }
}

impl std::error::Error for CloakUnsupported {}

/// The windows whose program did not answer when it was last asked.
///
/// A frozen program holds up every call that waits on its window, and the loop
/// is one thread: while it waits, no key works and `mochic stop` is not heard.
///
/// What was written to a silent window waits in its queue, and its first answer
/// can come before that queue has run. So it stays behind until it answers a
/// second time: a direct call in between would overtake the ones before it.
#[derive(Debug, Default)]
pub struct Silent(RwLock<BTreeMap<Hwnd, Standing>>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    Silent,
    Behind,
}

impl Silent {
    /// Nobody is silent yet.
    pub const fn new() -> Self {
        Self(RwLock::new(BTreeMap::new()))
    }

    /// Asks each window again and keeps the answer.
    pub fn ask(&self, windows: &[Hwnd], mut answers: impl FnMut(Hwnd) -> bool) {
        for &hwnd in windows {
            let silent = !answers(hwnd);
            let mut list = self.0.write().unwrap_or_else(PoisonError::into_inner);
            if !silent {
                if list.remove(&hwnd) == Some(Standing::Silent) {
                    list.insert(hwnd, Standing::Behind);
                }
            } else if list.insert(hwnd, Standing::Silent) != Some(Standing::Silent) {
                tracing::info!(%hwnd, "the program does not answer, mochi does not wait for it");
            }
        }
    }

    /// Whether this window did not answer the last time.
    pub fn contains(&self, hwnd: Hwnd) -> bool {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&hwnd)
            == Some(&Standing::Silent)
    }

    /// Whether what was posted to this window may still be waiting.
    pub fn is_behind(&self, hwnd: Hwnd) -> bool {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&hwnd)
    }
}

/// Runs `call` on the connection that was kept, or on a new one, and keeps it.
///
/// The other end of a kept connection can be gone: Explorer restarts and every
/// proxy into it is dead. Such a call connects again and is repeated, once. An
/// error the other end gave as its answer (`is_dead` says no) is not repeated,
/// and neither is a call on a connection that is new.
///
/// # Errors
///
/// What `connect` or the last `call` says.
pub fn on_connection<C, T, E>(
    kept: &mut Option<C>,
    connect: impl Fn() -> std::result::Result<C, E>,
    call: impl Fn(&C) -> std::result::Result<T, E>,
    is_dead: impl Fn(&E) -> bool,
) -> std::result::Result<T, E> {
    if let Some(connection) = kept.take() {
        let result = call(&connection);
        if !result.as_ref().is_err_and(&is_dead) {
            *kept = Some(connection);
            return result;
        }
    }
    let connection = connect()?;
    let result = call(&connection);
    if !result.as_ref().is_err_and(&is_dead) {
        *kept = Some(connection);
    }
    result
}

/// Where a window should end up in the z-order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ZOrder {
    /// Leave the z-order alone.
    #[default]
    Keep,
    /// Put the window at the top of its band.
    Top,
    /// Put the window at the bottom.
    Bottom,
    /// Make the window topmost.
    TopMost,
    /// Take the window out of the topmost band.
    NoTopMost,
}

/// One window move, as handed to [`Platform::set_positions`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowPlacement {
    /// Window to move.
    pub hwnd: Hwnd,
    /// Target rectangle, in physical pixels, describing the perceived frame.
    /// The implementation compensates for the invisible resize border itself.
    pub rect: Rect,
    /// Where the window should sit in the z-order.
    pub z: ZOrder,
}

impl WindowPlacement {
    /// A placement that only moves the window.
    pub const fn new(hwnd: Hwnd, rect: Rect) -> Self {
        Self {
            hwnd,
            rect,
            z: ZOrder::Keep,
        }
    }
}

/// How a window should be shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShowState {
    /// Restore a minimized or maximized window to its normal size.
    Restore,
    /// Minimize the window.
    Minimize,
    /// Minimize the window and leave the activation where it is.
    MinimizeNoActivate,
    /// Maximize the window.
    Maximize,
    /// Bring a minimized window back and leave the activation where it is.
    RestoreNoActivate,
    /// Show a hidden window without activating it.
    ShowNoActivate,
    /// Hide the window outright. Prefer cloaking, which is far less invasive.
    Hide,
}

/// The whole Win32 surface Mochi uses, behind one trait.
///
/// Read operations are safe to run next to another window manager. Every write
/// operation is marked as such and is a no-op under `--dry-run`.
pub trait Platform: Send + Sync {
    /// A name for logs: `win32` or `dry-run`.
    fn name(&self) -> &'static str;

    // ---- reads ----------------------------------------------------------

    /// Enumerates the attached monitors in `EnumDisplayMonitors` order.
    fn monitors(&self) -> Result<Vec<MonitorInfo>>;

    /// Enumerates every top-level window, manageable or not.
    fn windows(&self) -> Result<Vec<WindowInfo>>;

    /// Reads everything about one window.
    fn window_info(&self, hwnd: Hwnd) -> Result<WindowInfo>;

    /// The current foreground window, if there is one.
    fn foreground_window(&self) -> Option<Hwnd>;

    /// The top-level window under a screen point.
    fn window_at(&self, x: i32, y: i32) -> Option<Hwnd>;

    /// The mouse position in virtual screen coordinates.
    fn cursor_position(&self) -> Result<(i32, i32)>;

    /// Whether a mouse button is held down.
    fn is_button_held(&self) -> bool {
        false
    }

    /// Whether Windows currently has the window maximized.
    ///
    /// Deliberately its own call rather than a field of [`WindowInfo`]: this is
    /// asked on the location-change path, which is the flood path, and reading
    /// a whole `WindowInfo` there would cost a process handle open and a dozen
    /// cross-process calls per event. `IsZoomed` is a flag read.
    fn is_maximized(&self, hwnd: Hwnd) -> bool;

    /// The window's style and rect, for [`types::is_fullscreen`].
    ///
    /// Its own call for the same reason as [`Platform::is_maximized`]: it is
    /// asked on every location change of a managed window. Two plain reads.
    /// `None` when the handle is no longer a window.
    fn window_shape(&self, hwnd: Hwnd) -> Option<types::WindowShape>;

    /// The rectangle the user sees as the window: the window rect without
    /// the invisible resize border.
    ///
    /// Its own call for the same reason as [`Platform::is_maximized`]: it is
    /// asked on every location change of a tiled window. `None` when the
    /// handle is no longer a window.
    fn visible_frame(&self, hwnd: Hwnd) -> Option<Rect> {
        self.window_info(hwnd).ok().map(|info| info.visible_frame())
    }

    /// The smallest visible frame the window accepts, in logical pixels: its
    /// size at 96 DPI.
    ///
    /// Many applications will not shrink below a size of their own and say
    /// so when Windows asks, which it does before every resize. Mochi asks
    /// the same question so the layout can leave the window that room,
    /// rather than hand it a tile it spills out of. `None` when the window
    /// did not answer in time, which is also the answer of a platform that
    /// has no such notion.
    ///
    /// A message to the window's own thread, so it is never asked on the
    /// flood path: once when a window is managed, and again when a tiled
    /// window has settled bigger than its tile.
    fn min_size(&self, _hwnd: Hwnd) -> Option<MinSize> {
        None
    }

    /// Whether the window belongs to a process that outranks Mochi.
    ///
    /// Asked by opening the process, not by reading a token: Windows refuses
    /// a normal process even `PROCESS_QUERY_LIMITED_INFORMATION` on an
    /// elevated one, so the refusal itself is the answer and costs one call.
    ///
    /// This is worth surfacing for a reason beyond tiling. The same boundary
    /// blocks a low-level keyboard hook: while a window that outranks Mochi
    /// holds the focus, Windows delivers it none of the key presses, so every
    /// binding silently stops working and nothing on screen says why.
    fn outranks_us(&self, hwnd: Hwnd) -> bool;

    /// Whether this daemon process runs as administrator.
    ///
    /// Decided when the process was started and never changes, so it is read
    /// once. With it true no window outranks Mochi; a platform that has no
    /// such notion answers false.
    fn is_elevated(&self) -> bool {
        false
    }

    /// Whether the window is on screen right now: visible, and not cloaked.
    ///
    /// Its own call for the same reason as [`Platform::is_maximized`]: this is
    /// asked about every window that should be on screen, on every event, and
    /// reading a whole [`WindowInfo`] there would cost a process handle open
    /// and a dozen cross-process calls each time. Both halves are flag reads.
    ///
    /// A handle that is no longer a window answers `true`, so that a window
    /// which has simply died is left to the destroy path rather than being
    /// swept up here.
    fn is_on_screen(&self, hwnd: Hwnd) -> bool;

    /// Whether the window is minimized. One flag read, for the same reason as
    /// [`Platform::is_on_screen`]. A handle that is no longer a window answers
    /// false.
    fn is_minimized(&self, hwnd: Hwnd) -> bool;

    /// Whether the window carries the [`NO_TILING`] property.
    ///
    /// Its own call for the same reason as [`Platform::is_on_screen`]: it is
    /// asked about every managed window on every event, the flood path
    /// included, because the property can be set without any event at all.
    /// One property read. A handle that is no longer a window answers false.
    fn no_tiling(&self, hwnd: Hwnd) -> bool;

    /// Windows that have turned a call down since this was last asked, and so
    /// can no longer be tiled.
    ///
    /// Whether Mochi is allowed to touch a window is only ever discovered by
    /// trying, and trying happens deep inside a layout pass, often on the
    /// animation thread. This is how that discovery gets back to the model,
    /// which has to let the window go: one it cannot move keeps a tile it can
    /// never be put in, so the tile stays empty, its border is drawn around
    /// nothing and every other window on the screen is squeezed around a hole.
    ///
    /// Draining rather than reading, so each window is reported once. The
    /// default is empty, which is right for every platform that has no such
    /// notion.
    fn take_unreachable(&self) -> Vec<Hwnd> {
        Vec::new()
    }

    /// Asks whether the programs behind these windows answer, and remembers it
    /// until they are asked again.
    ///
    /// Asked before a write that would wait on the window's own thread. The
    /// write then posts to a window that is silent instead of waiting for it.
    /// Short for a healthy program, and bounded for a frozen one. The default
    /// asks nobody, which is right for a platform whose writes never wait.
    fn ask(&self, _windows: &[Hwnd]) {}

    /// Whether the window did not answer when it was last asked.
    ///
    /// What was written to such a window has been posted, not done.
    fn is_silent(&self, _hwnd: Hwnd) -> bool {
        false
    }

    /// Whether what was posted to the window may not have run yet: it is
    /// silent, or it has only just begun to answer again.
    fn is_behind(&self, hwnd: Hwnd) -> bool {
        self.is_silent(hwnd)
    }

    // ---- writes ---------------------------------------------------------

    /// WRITE. Moves and resizes several windows in one `DeferWindowPos` batch.
    ///
    /// A window of the browser engine and a silent one leave the batch: their
    /// move is posted to their own thread, so it may not have landed yet when
    /// this returns.
    fn set_positions(&self, placements: &[WindowPlacement]) -> Result<()>;

    /// WRITE. Moves and resizes one window.
    fn set_position(&self, placement: &WindowPlacement) -> Result<()> {
        self.set_positions(std::slice::from_ref(placement))
    }

    /// WRITE. Hides or reveals a window with `DWMWA_CLOAK`.
    fn set_cloaked(&self, hwnd: Hwnd, cloaked: bool) -> Result<()>;

    /// WRITE. Calls `ShowWindow`. In and out of minimized or maximized, a window
    /// with a GPU child gets it posted, so the state can land after this returns.
    /// A silent window gets every state posted.
    fn show(&self, hwnd: Hwnd, state: ShowState) -> Result<()>;

    /// WRITE. Brings a window to the foreground, thread-input dance included.
    fn focus(&self, hwnd: Hwnd) -> Result<()>;

    /// WRITE. Takes the keyboard off every window, leaving the desktop with it.
    ///
    /// Used when the focused monitor moves to a workspace that has no window on
    /// it. Nothing can be focused there, and leaving the keyboard on the window
    /// the user just navigated away from means typing into a screen they are no
    /// longer looking at.
    fn focus_desktop(&self) -> Result<()>;

    /// WRITE. Posts `WM_CLOSE`, which asks the window to close but never forces it.
    fn close(&self, hwnd: Hwnd) -> Result<()>;

    /// WRITE. Sets per-window alpha, or clears it with `None`.
    ///
    /// A silent window is made opaque and keeps its layered style, which only
    /// its own thread can take off. That is an error: it is still owed.
    fn set_transparency(&self, hwnd: Hwnd, alpha: Option<u8>) -> Result<()>;

    /// WRITE. Adds or removes `WS_EX_TOPMOST`.
    fn set_topmost(&self, hwnd: Hwnd, topmost: bool) -> Result<()>;

    /// WRITE. Warps the mouse, for `mouse-follows-focus`.
    fn set_cursor_position(&self, x: i32, y: i32) -> Result<()>;
}

/// Builds the platform the daemon should use.
///
/// With `dry_run` the reads are still real; only the writes become log lines.
/// With `simulated_monitors` the monitors are read from that file and
/// everything else stays real. The result is shared with the mouse tracker,
/// hence the `Arc`.
///
/// # Errors
/// When the simulated monitors cannot be read.
pub fn new(
    dry_run: bool,
    simulated_monitors: Option<&std::path::Path>,
) -> Result<std::sync::Arc<dyn Platform>> {
    let platform: std::sync::Arc<dyn Platform> = if dry_run {
        std::sync::Arc::new(DryRunPlatform::new(Win32Platform::new()))
    } else {
        std::sync::Arc::new(Win32Platform::new())
    };
    Ok(match simulated_monitors {
        Some(path) => std::sync::Arc::new(SimulatedMonitors::new(platform, path)?),
        None => platform,
    })
}

#[cfg(test)]
mod tests {
    use super::{Hwnd, Silent, on_connection};

    #[derive(Debug, PartialEq, Eq)]
    enum Failure {
        Dead,
        NoView,
    }

    /// Connection 0 is the one a restart of Explorer killed. Answers the
    /// result, the connections the call ran on, and what is kept.
    fn run(
        kept: Option<u32>,
        connects: bool,
        answer: impl Fn(u32) -> Result<(), Failure>,
    ) -> (Result<(), Failure>, Vec<u32>, Option<u32>) {
        let calls = std::cell::RefCell::new(Vec::new());
        let mut kept = kept;
        let result = on_connection(
            &mut kept,
            || if connects { Ok(1) } else { Err(Failure::Dead) },
            |connection| {
                calls.borrow_mut().push(*connection);
                answer(*connection)
            },
            |e| *e == Failure::Dead,
        );
        (result, calls.into_inner(), kept)
    }

    #[test]
    fn the_first_call_after_the_other_end_restarted_works() {
        let dead_at_0 = |c| if c == 0 { Err(Failure::Dead) } else { Ok(()) };
        assert_eq!(run(Some(0), true, dead_at_0), (Ok(()), vec![0, 1], Some(1)));
    }

    #[test]
    fn a_call_is_repeated_once_and_only_on_a_kept_connection() {
        let dead = |_| Err(Failure::Dead);
        assert_eq!(
            run(Some(0), true, dead),
            (Err(Failure::Dead), vec![0, 1], None)
        );
        assert_eq!(run(None, true, dead), (Err(Failure::Dead), vec![1], None));
        assert_eq!(
            run(Some(0), false, dead),
            (Err(Failure::Dead), vec![0], None),
            "nothing to connect to yet"
        );
    }

    #[test]
    fn an_answer_is_not_asked_for_twice() {
        let no_view = |_| Err(Failure::NoView);
        assert_eq!(
            run(Some(0), true, no_view),
            (Err(Failure::NoView), vec![0], Some(0))
        );
        assert_eq!(run(Some(0), true, |_| Ok(())), (Ok(()), vec![0], Some(0)));
    }

    #[test]
    fn a_window_is_behind_until_its_second_answer() {
        let (silent, hwnd) = (Silent::new(), Hwnd(1));
        silent.ask(&[hwnd], |_| true);
        assert!(!silent.is_behind(hwnd), "a healthy program");
        silent.ask(&[hwnd], |_| false);
        assert!(silent.contains(hwnd) && silent.is_behind(hwnd));
        silent.ask(&[hwnd], |_| true);
        assert!(!silent.contains(hwnd) && silent.is_behind(hwnd));
        silent.ask(&[hwnd], |_| true);
        assert!(!silent.contains(hwnd) && !silent.is_behind(hwnd));
    }
}
