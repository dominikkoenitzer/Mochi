//! The window manager loop.
//!
//! One thread owns the [`mochi_core::State`] tree and consumes one channel.
//! Every other thread in the daemon is a producer: the WinEvent hooks, the
//! hidden message window, the mouse tracker, the configuration watcher and the
//! IPC server. There is no shared mutable state and therefore no lock ordering
//! to get wrong.
//!
//! # The shape of one turn
//!
//! Everything that changes the desktop follows the same three steps: translate
//! the event or the command into a call on [`mochi_core::State`], take the
//! [`Changes`] it hands back, and apply them to real windows in one private
//! `apply_changes` step. Nothing else in the daemon writes to a window.
//!
//! # Visuals
//!
//! Borders, transparency and animations are drawn by [`crate::visuals`]. The
//! configuration they were built from is kept in `visual_config`, so a
//! `mochic border-width` can change one key and push it into the managers
//! straight away instead of waiting for the next reload.
//!
//! # Scratchpads
//!
//! A scratchpad window lives in `scratchpads`, never in the model, so no layout
//! ever gives it a tile. It is taken off screen and put back through the same
//! `hide_window` and `show_window` as a workspace switch, which is what puts it
//! in the crash record: `mochic stop`, `restore-windows` and the next start
//! after a hard kill bring it back like any other hidden window. Placing it is
//! the one position written outside `apply_changes`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use mochi_client::{
    BooleanState, Command, Notification, NotificationEvent, QueryTarget, Response, WindowRef,
};
use mochi_core::config::{AnimationConfig, Colour, Config};
use mochi_core::model::{HidingBehaviour, Monitor, Window, WindowId, WorkspaceRef};
use mochi_core::ops::TilePlace;
use mochi_core::rules::{
    ApplicationIdentifier, MatchingRule, MatchingStrategy, RuleDecision, WindowInfo as RuleInfo,
};
use mochi_core::{Changes, Rect, State as CoreState};

use crate::config;
use crate::events::hotkey::{Gate, HotkeyDaemon};
use crate::events::{Event, EventReceiver, EventSender, MonitorEventKind, Redraw, WindowEventKind};
use crate::ipc::Subscribers;
use crate::lost::{self, LostScreen, Onto, Origin};
use crate::platform::types::FRAME_WINDOW_CLASS;
use crate::platform::types::Unmanageable;
use crate::platform::{
    CloakUnsupported, Hwnd, MonitorInfo, Platform, ShowState, WindowInfo, is_manageable_with,
};
use crate::state::{State, snapshot};

/// Why a daemon holds no keyboard hook, so a command that needs one can say so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoHook {
    /// Started with `--no-hotkeys`.
    Flag,
    /// A dry run never installs the hook.
    DryRun,
    /// The hook was asked for and Windows did not install it.
    Failed,
}

impl NoHook {
    /// What a command that needs the keyboard hook answers without one.
    const fn reason(self) -> &'static str {
        match self {
            Self::Flag => "this daemon binds no keys, it was started with --no-hotkeys",
            Self::DryRun => "this daemon binds no keys, it is a dry run",
            Self::Failed => "this daemon binds no keys, its keyboard hook could not be installed",
        }
    }

    /// The `hook` field of `mochic hotkeys`.
    const fn as_str(self) -> &'static str {
        match self {
            Self::Flag => "no-hotkeys",
            Self::DryRun => "dry-run",
            Self::Failed => "failed",
        }
    }
}

/// What a command that would change the desktop answers while paused.
const PAUSED: &str = "mochi is paused, nothing was changed";

/// How long a `slow_application_identifiers` window is given to finish opening
/// before the layout is applied to it a second time.
const SLOW_APPLICATION_SETTLE: std::time::Duration = std::time::Duration::from_millis(250);

/// How long the displays have to stay unchanged before the browser engine
/// windows are redrawn. Switching a screen on or off arrives as a burst of
/// display changes over a second or two, and a redraw in the middle of the
/// burst is undone by the next change.
const DISPLAY_SETTLE: std::time::Duration = std::time::Duration::from_secs(3);

/// How long a tiled window that came out bigger than its tile is left to
/// settle before it is asked for its minimum size again. Longer than a layout
/// animation, which passes through every size between the old tile and the
/// new one, so what is measured is where the window stopped.
const MIN_SIZE_SETTLE: std::time::Duration = std::time::Duration::from_millis(500);

/// How many pixels a window may come out bigger than its tile before it counts
/// as refusing it. Rounding between logical and physical pixels is worth one.
const MIN_SIZE_SLACK: i32 = 2;

/// How many new answers from one window are laid out within
/// [`MIN_SIZE_CHANGE_WINDOW`]. A real application settles on its minimum; one
/// whose answer changes every time it is placed would otherwise be retiled
/// for as long as it keeps doing it.
const MIN_SIZE_CHANGES: u32 = 3;

/// The stretch of time [`MIN_SIZE_CHANGES`] counts over.
const MIN_SIZE_CHANGE_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a window being redrawn stays minimized. The engine has to see the
/// minimize and let go of its broken surface before the restore asks it for a
/// new one; a restore straight after the minimize can arrive before that.
const REDRAW_MINIMIZED_FOR: std::time::Duration = std::time::Duration::from_millis(600);

/// How long a scratchpad's `command` is given to open the window it is waiting
/// for. The first matching window inside it is claimed, and a second toggle in
/// the meantime does not start a second copy.
const SCRATCHPAD_LAUNCH_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);

/// What a scratchpad command answers for a window that runs as administrator.
const SCRATCHPAD_ELEVATED: &str = "the window runs as administrator and mochi does not, \
     so Windows will not let mochi move or hide it";

/// The `mochic hotkeys` rows of a set of bindings: the top level in file
/// order, then every `mode` block's, carrying the name of its mode.
fn rows_of(bindings: &mochi_hotkey::Bindings) -> Vec<HotkeyRow> {
    let row = |mode: Option<&str>, binding: &mochi_hotkey::Binding| HotkeyRow {
        mode: mode.map(str::to_owned),
        keys: binding.trigger.to_string(),
        command: binding.source.clone(),
    };
    let top = bindings.iter().map(|binding| row(None, binding));
    let modes = bindings.modes().flat_map(|mode| {
        mode.iter()
            .map(move |binding| row(Some(mode.name()), binding))
    });
    top.chain(modes).collect()
}

/// One line of `mochic hotkeys`.
#[derive(Debug, Clone)]
struct HotkeyRow {
    /// The `mode` block the binding is in, `None` for the top level.
    mode: Option<String>,
    keys: String,
    command: String,
}

/// The freshly loaded configuration, with every visual key the file does not
/// carry taken from the one in force.
///
/// The same rule `Settings::apply` follows, applied to the copy the border,
/// transparency and animation managers are built from, so the two cannot drift
/// apart. A file that *does* set a key wins, which is what makes editing the
/// file the way to undo a command.
fn keeping_visuals(mut loaded: Config, live: &Config) -> Config {
    loaded.border = loaded.border.or(live.border);
    loaded.border_width = loaded.border_width.or(live.border_width);
    loaded.border_offset = loaded.border_offset.or(live.border_offset);
    loaded.border_style = loaded.border_style.or(live.border_style);
    loaded.border_colours = loaded.border_colours.or(live.border_colours);
    loaded.transparency = loaded.transparency.or(live.transparency);
    loaded.transparency_alpha = loaded.transparency_alpha.or(live.transparency_alpha);

    match (loaded.animation.as_mut(), live.animation) {
        (Some(fresh), Some(current)) => {
            fresh.enabled = fresh.enabled.or(current.enabled);
            fresh.duration = fresh.duration.or(current.duration);
            fresh.style = fresh.style.or(current.style);
            fresh.fps = fresh.fps.or(current.fps);
        }
        (None, Some(current)) => loaded.animation = Some(current),
        _ => {}
    }

    loaded
}

/// The hotkey file to read on a reload.
///
/// The file is accepted under two names, and renaming it from the borrowed one
/// to Mochi's own is a thing a user does exactly once, on purpose. Re-reading
/// whichever name happened to exist at startup would find nothing there, and a
/// missing hotkey file is deliberately not an error, so the whole keyboard
/// would come unbound without a word being logged.
///
/// `candidates` is empty when the path was named rather than found, and then
/// the named path is the only answer: `--hotkeys` means that file.
fn hotkey_file_now(current: &std::path::Path, candidates: &[PathBuf]) -> PathBuf {
    candidates
        .iter()
        .find(|candidate| candidate.exists())
        .cloned()
        .unwrap_or_else(|| current.to_path_buf())
}

/// Where a tile that is fullscreen on another screen belongs.
#[derive(Debug)]
struct Home {
    monitor: isize,
    /// Finds the screen again when a display change gave it a new handle.
    device: String,
    place: TilePlace,
}

/// Whether the loop keeps going.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    /// Wait for the next event.
    Continue,
    /// Leave the loop and shut down.
    Stop,
}

/// Every window Mochi has taken off screen, and how.
///
/// This is the list [`WindowManager::restore_all`] and the panic hook work
/// from, so it has to be exact: an entry that is not really hidden costs one
/// pointless call, a hidden window that is *missing* from here is a window the
/// user cannot get back without another window manager.
#[derive(Debug, Default)]
pub struct Hidden {
    windows: BTreeMap<Hwnd, HidingBehaviour>,
    faded: BTreeSet<Hwnd>,
    /// Where the record is mirrored so a crash can be undone, and what is
    /// needed to tell a reused handle from the window that was hidden.
    record: Option<PathBuf>,
    identity: BTreeMap<Hwnd, (u32, String)>,
    /// What the last restore told to come back without seeing it back.
    owed: BTreeSet<Hwnd>,
}

impl Hidden {
    /// Mirrors every change to `path`, so the next start can undo a crash.
    pub fn with_record(path: PathBuf) -> Self {
        Self {
            record: Some(path),
            ..Self::default()
        }
    }

    /// Takes over the entries a previous session could not put back.
    ///
    /// Written straight into the in-memory sets without touching the file:
    /// what is on disk already says exactly this, and rewriting it here would
    /// be a no-op that could only go wrong.
    pub fn adopt(&mut self, entries: Vec<crate::recover::Entry>) {
        for entry in entries {
            let hwnd = Hwnd(entry.hwnd);
            if entry.pid != 0 || !entry.class.is_empty() {
                self.identity.insert(hwnd, (entry.pid, entry.class));
            }
            if let Some(behaviour) = entry.behaviour {
                self.windows.insert(hwnd, behaviour);
            }
            if entry.faded {
                self.faded.insert(hwnd);
            }
        }
    }

    /// Remembers how to recognise a window, so a reused handle is not touched.
    pub fn identify(&mut self, hwnd: Hwnd, pid: u32, class: &str) {
        self.identity.insert(hwnd, (pid, class.to_owned()));
    }

    /// Records that a window was taken off screen with `behaviour`.
    pub fn hide(&mut self, hwnd: Hwnd, behaviour: HidingBehaviour) {
        self.owed.remove(&hwnd);
        self.windows.insert(hwnd, behaviour);
        self.write();
    }

    /// What the record says about one window, for [`Hidden::put_back`].
    fn note_of(&self, hwnd: Hwnd) -> (Option<HidingBehaviour>, Option<(u32, String)>) {
        (
            self.windows.get(&hwnd).copied(),
            self.identity.get(&hwnd).cloned(),
        )
    }

    /// Makes the record say again what it said before a hide that failed.
    fn put_back(
        &mut self,
        hwnd: Hwnd,
        (behaviour, identity): (Option<HidingBehaviour>, Option<(u32, String)>),
    ) {
        match behaviour {
            Some(behaviour) => self.windows.insert(hwnd, behaviour),
            None => self.windows.remove(&hwnd),
        };
        match identity {
            Some(identity) => self.identity.insert(hwnd, identity),
            None => self.identity.remove(&hwnd),
        };
        self.write();
    }

    /// How a window was taken off screen, without forgetting it.
    ///
    /// The read half of [`Hidden::show`], so a caller can find out what to
    /// undo, undo it, and only then let go of the record.
    pub fn behaviour_of(&self, hwnd: Hwnd) -> Option<HidingBehaviour> {
        self.windows.get(&hwnd).copied()
    }

    /// Forgets a window and reports how it had been hidden.
    pub fn show(&mut self, hwnd: Hwnd) -> Option<HidingBehaviour> {
        self.owed.remove(&hwnd);
        let previous = self.windows.remove(&hwnd);
        if previous.is_some() {
            // Nothing is holding this handle any more, so the note on how to
            // recognise it goes too. It used to be kept until the next restore,
            // which is once per session: the map grew by one entry for every
            // distinct window ever hidden, and a stale entry could later be
            // written against a handle Windows had recycled for someone else.
            if !self.faded.contains(&hwnd) {
                self.identity.remove(&hwnd);
            }
            self.write();
        }
        previous
    }

    /// Writes the mirror, if there is one.
    fn write(&self) {
        let Some(path) = self.record.as_deref() else {
            return;
        };
        // Every window Mochi has touched, not only the hidden ones. A window
        // that is merely faded is still Mochi's doing and is left translucent
        // by a hard kill, with nothing on disk that says who did it or that it
        // is on screen at all.
        let mut handles: BTreeSet<Hwnd> = self.windows.keys().copied().collect();
        handles.extend(self.faded.iter().copied());
        let entries: Vec<crate::recover::Entry> = handles
            .into_iter()
            .map(|hwnd| {
                let (pid, class) = self.identity.get(&hwnd).cloned().unwrap_or_default();
                crate::recover::Entry {
                    hwnd: hwnd.0,
                    pid,
                    class,
                    behaviour: self.windows.get(&hwnd).copied(),
                    faded: self.faded.contains(&hwnd),
                }
            })
            .collect();
        crate::recover::save(path, &entries);
    }

    /// Every window Mochi currently has off screen.
    pub fn handles(&self) -> Vec<Hwnd> {
        self.windows.keys().copied().collect()
    }

    /// True when Mochi is the reason the window is off screen.
    pub fn contains(&self, hwnd: Hwnd) -> bool {
        self.windows.contains_key(&hwnd)
    }

    /// Records that Mochi set an alpha value on a window.
    pub fn fade(&mut self, hwnd: Hwnd) {
        // Only when something actually changed, the way `unfade` already does
        // it. The caller re-fades the whole unfocused set on every pass, so an
        // unconditional write meant one full serialise-and-rename of the crash
        // record per faded window per focus change: a dozen windows open and
        // one alt-tab was a dozen file writes, synchronously, on the thread
        // that also has to answer every hotkey.
        if self.faded.insert(hwnd) {
            self.write();
        }
    }

    /// Forgets that Mochi had faded a window, because it has since been put
    /// back to opaque. Does not touch the window itself.
    pub fn unfade(&mut self, hwnd: Hwnd) {
        if self.faded.remove(&hwnd) {
            if !self.windows.contains_key(&hwnd) {
                self.identity.remove(&hwnd);
            }
            self.write();
        }
    }

    /// How many windows are off screen because of Mochi.
    pub fn len(&self) -> usize {
        self.windows.len()
    }

    /// True when Mochi is hiding nothing.
    pub fn is_empty(&self) -> bool {
        self.windows.is_empty() && self.faded.is_empty()
    }

    /// Everything Mochi owes the user back, emptying the in-memory record.
    ///
    /// The mirror on disk is deliberately left alone here. It is the only
    /// thing that knows where these windows went, the restore loop that
    /// follows is not instant, and the console close path is killed by the OS
    /// after a fixed timeout: erasing the file first means every window that
    /// did not get its turn is lost with nothing left pointing at it. A record
    /// that still names a window already back on screen costs one harmless
    /// call on the next start. [`Hidden::settle`] replaces it at the end.
    fn drain(&mut self) -> (Vec<(Hwnd, HidingBehaviour)>, Vec<Hwnd>) {
        (
            std::mem::take(&mut self.windows).into_iter().collect(),
            std::mem::take(&mut self.faded).into_iter().collect(),
        )
    }

    /// Takes back whatever the restore could not deal with and rewrites the
    /// mirror, which empties it when there is nothing left.
    fn settle(&mut self, windows: Vec<(Hwnd, HidingBehaviour)>, faded: Vec<Hwnd>) {
        self.owed = windows.iter().map(|&(hwnd, _)| hwnd).collect();
        self.windows.extend(windows);
        self.faded.extend(faded);
        let live: Vec<Hwnd> = self
            .windows
            .keys()
            .copied()
            .chain(self.faded.iter().copied())
            .collect();
        self.identity.retain(|hwnd, _| live.contains(hwnd));
        self.write();
    }
}

/// Whether this command is one that acts on whatever window is focused.
///
/// `unmanaged_window_operation_behaviour` is documented as deciding whether a
/// command aimed at a window Mochi does not manage runs anyway or is refused,
/// and the setting was stored, reported by `mochic state` and read by nothing:
/// under `no-op` every one of these behaved exactly as under `op`.
///
/// Only commands that reach for the focused window are listed. Anything that
/// names its own target, asks a question, or changes a global setting is not
/// aimed at a window at all and is never refused.
fn acts_on_the_focused_window(command: &Command) -> bool {
    matches!(
        command,
        Command::Focus { .. }
            | Command::CycleFocus { .. }
            | Command::Move { .. }
            | Command::CycleMove { .. }
            | Command::ResizeAxis { .. }
            | Command::ResizeEdge { .. }
            | Command::Promote
            | Command::PromoteFocus
            | Command::ToggleFloat
            | Command::ToggleMaximize
            | Command::ToggleMonocle
            | Command::Minimize
            | Command::Close
            | Command::Unmanage
            | Command::Stack { .. }
            | Command::Unstack
            | Command::StackAll
            | Command::UnstackAll
            | Command::CycleStack { .. }
            | Command::FocusStackWindow { .. }
            | Command::MoveToWorkspace { .. }
            | Command::SendToWorkspace { .. }
            | Command::MoveToNamedWorkspace { .. }
            | Command::SendToNamedWorkspace { .. }
            | Command::MoveToMonitor { .. }
            | Command::SendToMonitor { .. }
    )
}

/// The hiding record, whatever state the mutex is in.
///
/// Poison is deliberately ignored, as it already is on the restore path. It
/// used to make every other reader skip itself, and `hide_window` is one of
/// them: it still cloaked the window, then failed to write it down, so the
/// window went off screen with no entry in memory and none on disk. Not in
/// the restore hook, not in the crash mirror, invisible to `restore-windows`.
/// The data behind this mutex is a map of window handles; a panic elsewhere
/// cannot make it meaningless, and pretending that it did is what loses a
/// window for good.
fn record(hidden: &Mutex<Hidden>) -> std::sync::MutexGuard<'_, Hidden> {
    hidden
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Whether the window is the desktop, the taskbar or another part of the shell.
fn is_shell(info: &WindowInfo) -> bool {
    crate::platform::types::SHELL_CLASSES
        .iter()
        .any(|class| class.eq_ignore_ascii_case(&info.class))
}

/// Puts every window Mochi took off screen back, and clears any alpha it set.
///
/// The body of the restore hook, as a free function so that the panic hook, the
/// shutdown path and the tests all run exactly the same code. It empties the
/// record as it goes, so calling it twice is harmless.
pub fn restore(platform: &dyn Platform, hidden: &Mutex<Hidden>) {
    let (windows, faded, identity) = {
        let mut list = record(hidden);
        let identity = list.identity.clone();
        let (windows, faded) = list.drain();
        (windows, faded, identity)
    };
    // A window never changes its class, so another class means Windows gave the handle to someone else.
    let someone_else = |hwnd: Hwnd| {
        identity.get(&hwnd).is_some_and(|(_, class)| {
            !class.is_empty()
                && platform
                    .window_info(hwnd)
                    .is_ok_and(|info| info.class != *class)
        })
    };
    if windows.is_empty() && faded.is_empty() {
        tracing::info!("restore: mochi is not hiding a window");
        return;
    }
    tracing::warn!(
        count = windows.len(),
        "restore: putting windows back on screen"
    );
    let mut touched: BTreeSet<Hwnd> = windows.iter().map(|&(hwnd, _)| hwnd).collect();
    touched.extend(faded.iter().copied());
    platform.ask(&touched.into_iter().collect::<Vec<_>>());
    let mut owed = Vec::new();
    for (hwnd, behaviour) in windows {
        if someone_else(hwnd) {
            tracing::warn!(%hwnd, "restore: the handle belongs to another window now, leaving it alone");
            continue;
        }
        if let Err(e) = crate::recover::undo_hiding(platform, hwnd, behaviour) {
            // A window that now outranks Mochi will refuse this call today and
            // every time after, so writing it down again only guarantees the
            // same error at the next stop and the next start. The record is
            // what `mochic stop` keeps its promises from, and a promise that
            // can never be kept is worse than an honest refusal: it hides the
            // one window the user actually has to go and rescue by hand.
            // Permanent either way: `CloakUnsupported` means the shell has
            // no application view for this window and DWM only cloaks
            // windows of the calling process, so nothing left to call can
            // undo it; `outranks_us` means Windows refuses on sight.
            if e.downcast_ref::<CloakUnsupported>().is_some() || platform.outranks_us(hwnd) {
                tracing::warn!(
                    %hwnd,
                    "restore: mochi took this window off screen and can no longer put it back, \
                     because the window now outranks it. Bring it back from the taskbar or with \
                     alt+tab. Mochi is letting go of it rather than promising again"
                );
                continue;
            }
            tracing::error!(%hwnd, error = %e, "restore: could not show a window");
            owed.push((hwnd, behaviour));
        }
    }
    let mut still_faded = Vec::new();
    for hwnd in faded.into_iter().filter(|hwnd| !someone_else(*hwnd)) {
        if let Err(e) = platform.set_transparency(hwnd, None) {
            tracing::error!(%hwnd, error = %e, "restore: could not clear the alpha");
            still_faded.push(hwnd);
        }
    }
    // Only now, with every window either back or written down again.
    match hidden.lock() {
        Ok(mut list) => list.settle(owed, still_faded),
        Err(poisoned) => poisoned.into_inner().settle(owed, still_faded),
    }
}

/// A `workspace_rules` entry: where a window matching `rule` opens.
#[derive(Debug, Clone)]
struct WorkspaceRule {
    monitor: usize,
    workspace: usize,
    rule: MatchingRule,
    /// True for an `initial_workspace_rules` entry, which only applies the
    /// first time a window is seen.
    initial_only: bool,
}

/// A workspace rule a command added, with the screen it was added for.
///
/// The index alone is the position Windows enumerated that screen at, which
/// a display change can reorder; the device name and rectangle find the same
/// panel again, the way `display_index_preferences` and `monitor_index_preferences` do.
#[derive(Debug, Clone)]
struct AddedRule {
    rule: WorkspaceRule,
    device: String,
    size: Rect,
}

/// A `scratchpads` entry and the window it holds.
#[derive(Debug, Clone)]
struct Scratchpad {
    config: mochi_core::config::ScratchpadConfig,
    /// The window, once one has been found, started or claimed.
    hwnd: Option<Hwnd>,
    /// When `command` was started, for as long as its window has not appeared.
    launched: Option<std::time::Instant>,
}

impl Scratchpad {
    /// Whether a window that appears now is the one `command` was started for.
    fn is_waiting(&self) -> bool {
        self.hwnd.is_none()
            && self
                .launched
                .is_some_and(|at| at.elapsed() <= SCRATCHPAD_LAUNCH_WINDOW)
    }

    /// What is wrong when `command` ran and its wait ended with no window that matches.
    fn brought_no_window(&self) -> Option<String> {
        if let Some(command) = &self.config.command
            && self.hwnd.is_none()
            && self.launched.is_some()
            && !self.is_waiting()
        {
            let rule = serde_json::to_string(&self.config.rule).unwrap_or_default();
            return Some(format!(
                "the last run of the scratchpad {:?} command {command:?} brought no window that matches {rule}",
                self.config.name
            ));
        }
        None
    }
}

/// One redraw in flight: the windows it minimized.
#[derive(Debug, Clone)]
struct RedrawBatch {
    windows: Vec<Hwnd>,
    /// Those of them Windows had maximized when they went down.
    maximized: HashSet<Hwnd>,
}

/// What was focused, so a change can be announced to the subscribers.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Focus {
    monitor: usize,
    workspace: usize,
    window: Option<WindowId>,
    /// The layout and mirroring every workspace shows, by monitor and workspace.
    arrangements: Vec<(
        WorkspaceRef,
        mochi_core::layout::Layout,
        mochi_core::layout::Flip,
    )>,
}

/// A window that was restored and still read minimized.
#[derive(Debug, Clone, Copy)]
struct Return {
    /// When it was restored.
    since: std::time::Instant,
    /// Whether the restore is what brought it into the layout.
    joined: bool,
}

/// How a window that arrived maximized was told to go to its tile.
#[derive(Debug, Clone, Copy)]
struct Told {
    at: std::time::Instant,
    /// Whether it was in front, and so got the restore that activates.
    in_front: bool,
}

/// Owns the state and reacts to everything.
pub struct WindowManager {
    platform: Arc<dyn Platform>,
    rx: EventReceiver,
    tx: EventSender,
    /// The tiling model. Every command is a method on this.
    core: CoreState,
    /// The facts about this process that the model does not carry.
    session: State,
    subscribers: Subscribers,
    hidden: Arc<Mutex<Hidden>>,
    mouse: Option<crate::events::mouse::MouseTracker>,
    /// Classes `--manage-class` forces into management.
    manage_classes: Vec<String>,
    /// Where a new window opens, from `workspace_rules`.
    workspace_rules: Vec<WorkspaceRule>,
    /// Windows that have been routed once, for `initial_workspace_rules`.
    routed: HashSet<Hwnd>,
    /// Windows Mochi dropped from the model because the user minimized them.
    minimized: HashSet<Hwnd>,
    /// Windows Mochi told to minimize whose event has not come back yet. A busy
    /// window can report in when the reason is long over: after the restore of
    /// a redraw, or after the switch back to its workspace.
    minimize_unseen: HashSet<Hwnd>,
    /// Windows that were told to come back while their program did not answer.
    returning: BTreeSet<Hwnd>,
    /// Where Mochi sent each window last. A slow program can get there
    /// after the screen went, when no layout places the window any more.
    /// A floating window Mochi hides is noted where it was, as it stays there.
    placed: RefCell<HashMap<Hwnd, Rect>>,
    /// Floating windows fetched from a screen that went: where each lay, and
    /// where it was put. It goes back when that place is on a screen again.
    fetched: RefCell<HashMap<Hwnd, (Rect, Rect)>>,
    /// A session end was cancelled in a pause: its end puts the scratchpads away.
    scratchpads_owed: bool,
    /// Windows on their way out of a minimize, whoever restored them. Until its
    /// thread has worked, such a window still reads minimized.
    coming_back: HashMap<Hwnd, Return>,
    /// Windows that joined the layout maximized, and when each was told to go
    /// to its tile: `None` until its place is laid out for the first time.
    arrived_maximized: HashMap<Hwnd, Option<Told>>,
    /// Those of them noted because the model let go of their maximize while they were put away.
    released: HashSet<Hwnd>,
    /// When a window that was told to come back was last asked in vain.
    asked_again: Option<std::time::Instant>,
    /// The window the user is dragging or resizing, and its frame when the
    /// drag began, so the drop can tell a resize from a move.
    drag_start: Option<(Hwnd, Rect)>,
    /// Windows taken out with `unmanage`, kept out until `manage` or until they close.
    unmanaged_by_user: HashSet<Hwnd>,
    /// Windows that have taken a whole monitor over, and the monitor each one
    /// holds. See [`crate::platform::is_fullscreen`].
    ///
    /// Pure observation, like `minimized`: Mochi hides nothing and changes
    /// nothing about these windows, so nothing goes into the crash record. It
    /// only stops touching the monitor while the window is on screen there.
    fullscreen: BTreeMap<Hwnd, usize>,
    /// When each window appeared while Mochi was running, kept for
    /// [`DISPLAY_SETTLE`]. A window that goes fullscreen within that time is a
    /// game switching its display mode at start, and floats for its whole life.
    appeared: HashMap<Hwnd, std::time::Instant>,
    /// The windows that were fullscreen from their start. Kept until the
    /// window is destroyed, so a game that is minimized and restored is still
    /// floated when it comes back.
    floats_for_life: HashSet<Hwnd>,
    /// Those a pause kept from being floated, for its end.
    floats_owed: HashSet<Hwnd>,
    /// The tiles that are fullscreen on another screen than their own, and
    /// where each goes back to. Kept while such a window is minimized.
    homes: HashMap<Hwnd, Home>,
    /// The screens that went away, the one gone longest first.
    lost: Vec<LostScreen>,
    lost_key: u64,
    /// Windows that were minimized when their screen came back: that screen,
    /// and the workspace each belongs on.
    homeward: HashMap<Hwnd, (Onto, usize)>,
    /// Set while the user moves the focus: a command from a key or from
    /// `mochic`, the mouse with focus follows mouse, or a scratchpad they
    /// started. Mochi's own focus moves wait while a fullscreen window or one
    /// outside the layout is in front; the user's do not.
    asked_by_user: bool,
    /// Set while windows that are open already are taken in. None of them asks
    /// for the keyboard.
    adopting: bool,
    /// The windows asked whether they answer during the change set being
    /// applied, so that none is waited for twice. `None` between change sets.
    asked: Option<BTreeSet<Hwnd>>,
    /// Bumped on every display change, so that only the last one of a burst
    /// redraws the browser engine windows. See [`Redraw`].
    display_changes: u64,
    /// Browser engine windows Mochi had off screen during a display change.
    /// Each is owed the same redraw the moment it is shown again.
    redraw_owed: HashSet<Hwnd>,
    /// Tiled windows that came out bigger than their tile and are waiting to
    /// be asked for their minimum size again, so a window that keeps moving
    /// is asked once per settle rather than once per location change.
    min_size_checks: HashSet<Hwnd>,
    /// How many new minimum sizes each window has had laid out lately, and
    /// since when. See [`MIN_SIZE_CHANGES`].
    min_size_changes: HashMap<Hwnd, (u32, std::time::Instant)>,
    /// Redraws in flight, by batch, until their windows are restored.
    redraws: BTreeMap<u64, RedrawBatch>,
    /// The id the next redraw batch gets.
    next_redraw: u64,
    /// Rules a `mochic` command added, and the workspace rules with them.
    ///
    /// Kept because a reload REPLACES the rule sets rather than merging them:
    /// `Config::apply_to` assigns `state.rules` outright, unlike every other
    /// key, which is only written when the file names it. Without this, typing
    /// `mochic ignore-rule exe backdrop64.exe equals` and then editing any
    /// unrelated key in mochi.json silently threw the rule away, and the
    /// application it was keeping out started being tiled again with nothing
    /// logged. The visuals are already deliberately sticky across a reload for
    /// the same reason; rules were the one thing that was not.
    added_rules: Vec<(RuleDecision, MatchingRule)>,
    /// The application rules last read, kept in force while their file cannot be read.
    app_rules_read: Option<config::AppRules>,
    /// Why the application rules file named in the configuration is not in use.
    app_rules_problem: Option<String>,
    /// Workspace rules a `mochic` command added, rebuilt after every reload.
    added_workspace_rules: Vec<AddedRule>,
    /// The foreground window, as far as Mochi knows.
    foreground: Option<Hwnd>,
    /// Windows kept out of the model and summoned by name, in file order.
    ///
    /// Outside the model on purpose: nothing that computes a layout can see
    /// them, so no workspace switch cloaks one and no tile is ever reserved
    /// for a window that floats over all of them.
    scratchpads: Vec<Scratchpad>,
    /// The configuration the visuals were built from. Every tiling key ends
    /// up in the model, but these have no home except here, and a command
    /// that changes one has to hand the whole set back to the managers.
    visual_config: Config,
    /// Borders, transparency and animation. Optional in every part; a
    /// setting that is off means the matching manager does not exist.
    visuals: crate::visuals::Visuals,
    /// The keyboard hook, when this daemon binds keys at all.
    hotkeys: Option<HotkeyDaemon>,
    /// Why `hotkeys` is empty, read only while it is.
    no_hook: NoHook,
    /// The hotkey file, for a reload and for `mochic hotkeys`.
    hotkey_path: Option<PathBuf>,
    /// The gate and the pause to put back when game mode ends.
    before_game_mode: Option<(Gate, bool)>,
    /// Every name the hotkey file is accepted under, in preference order.
    ///
    /// Empty when the path was named on the command line or in the
    /// environment: that names one file and nothing else counts.
    hotkey_candidates: Vec<PathBuf>,
    /// One row per binding, the way `mochic hotkeys` prints them. Kept here
    /// rather than read back from the hook thread, which owns the bindings and
    /// must not be asked questions while it is matching key presses.
    hotkey_rows: Vec<HotkeyRow>,
    /// The lines of the hotkey file that did not parse.
    hotkey_errors: Vec<String>,
    /// Every notification this manager sent, recorded in tests only.
    ///
    /// [`Subscribers`] writes to named pipes, so a test that has not connected
    /// one has no way to see what went out, and "an event fired that should
    /// not have" is exactly what the tests below check.
    #[cfg(test)]
    sent: Mutex<Vec<NotificationEvent>>,
    /// Every scratchpad command line that would have been started, recorded
    /// in tests instead of starting anything.
    #[cfg(test)]
    launched: Mutex<Vec<String>>,
    /// Makes every scratchpad command in a test fail to start.
    #[cfg(test)]
    launch_fails: std::sync::atomic::AtomicBool,
}

impl WindowManager {
    /// Builds the manager, reads the configuration and takes over the desktop.
    ///
    /// The order matters: the monitors have to exist before the configuration
    /// can give them workspaces, and the workspaces have to exist before a
    /// window can be routed onto one.
    ///
    /// # Errors
    ///
    /// When the subscriber thread cannot be started. A configuration that does
    /// not parse is logged and the defaults are used, because a window manager
    /// that refuses to start leaves the user with no way to move a window.
    pub fn new(
        platform: Arc<dyn Platform>,
        tx: EventSender,
        rx: EventReceiver,
        session: State,
    ) -> Result<Self> {
        // A previous session may have been killed while windows were off
        // screen. Put those back before anything else looks at the desktop,
        // so they are enumerated and tiled like any other window.
        // A dry run takes no window off screen, so it has nothing to record and
        // nothing to recover. It must also not so much as open the file. The
        // record belongs to whichever daemon is really holding windows off
        // screen, there is exactly one of them per user, and every unit test in
        // this module builds its manager this way: pointed at the real path, a
        // test run replaced a live daemon's record with fake handles, and the
        // windows that daemon genuinely had cloaked would have had nothing left
        // on disk to bring them back the moment it stopped.
        let mut carried = Hidden::default();
        if session.dry_run {
            tracing::debug!("dry run: the off-screen record is left alone");
        } else {
            let record = crate::recover::default_path();
            let recovered = crate::recover::recover(platform.as_ref(), &record);
            if !recovered.back.is_empty() {
                tracing::info!(
                    count = recovered.back.len(),
                    "brought back windows a previous session left off screen"
                );
            }

            // Whatever the recovery could not finish is adopted, not started
            // over. A fresh record rewrites the file on its first hide, and the
            // entries the last session was still owed were the only thing that
            // knew those windows exist: not in the model, not enumerable while
            // cloaked, and gone from disk the moment any other window went off
            // screen.
            carried = Hidden::with_record(record);
            if !recovered.unfinished.is_empty() {
                tracing::warn!(
                    count = recovered.unfinished.len(),
                    "still holding windows a previous session could not put back"
                );
                carried.adopt(recovered.unfinished);
            }
        }
        // What the recovery could not finish can still be on its way.
        let returning = carried.handles().into_iter().collect();
        let hidden = Arc::new(Mutex::new(carried));
        let visuals = crate::visuals::Visuals::new(Arc::clone(&platform), Arc::clone(&hidden));
        let no_hook = if session.dry_run {
            NoHook::DryRun
        } else {
            NoHook::Flag
        };

        let mut wm = Self {
            platform,
            rx,
            tx,
            core: CoreState::new(),
            manage_classes: session.manage_classes.clone(),
            session,
            subscribers: Subscribers::start()?,
            hidden,
            mouse: None,
            workspace_rules: Vec::new(),
            routed: HashSet::new(),
            minimized: HashSet::new(),
            minimize_unseen: HashSet::new(),
            returning,
            placed: RefCell::default(),
            fetched: RefCell::default(),
            scratchpads_owed: false,
            coming_back: HashMap::new(),
            arrived_maximized: HashMap::new(),
            released: HashSet::new(),
            asked_again: None,
            drag_start: None,
            unmanaged_by_user: HashSet::new(),
            fullscreen: BTreeMap::new(),
            appeared: HashMap::new(),
            floats_for_life: HashSet::new(),
            floats_owed: HashSet::new(),
            homes: HashMap::new(),
            lost: Vec::new(),
            lost_key: 0,
            homeward: HashMap::new(),
            asked_by_user: false,
            adopting: false,
            asked: None,
            display_changes: 0,
            redraw_owed: HashSet::new(),
            min_size_checks: HashSet::new(),
            min_size_changes: HashMap::new(),
            redraws: BTreeMap::new(),
            next_redraw: 0,
            added_rules: Vec::new(),
            app_rules_read: None,
            app_rules_problem: None,
            added_workspace_rules: Vec::new(),
            foreground: None,
            scratchpads: Vec::new(),
            visual_config: Config::default(),
            visuals,
            hotkeys: None,
            no_hook,
            hotkey_path: None,
            before_game_mode: None,
            hotkey_candidates: Vec::new(),
            hotkey_rows: Vec::new(),
            hotkey_errors: Vec::new(),
            #[cfg(test)]
            sent: Mutex::new(Vec::new()),
            #[cfg(test)]
            launched: Mutex::new(Vec::new()),
            #[cfg(test)]
            launch_fails: std::sync::atomic::AtomicBool::new(false),
        };

        wm.refresh_monitors();
        let _ = wm.load_config();
        wm.adopt_existing_windows();
        // The model starts focused on the first monitor's first workspace,
        // which is rarely the screen the user is looking at. Caching the
        // foreground handle was not enough: nothing pointed the MODEL at it,
        // so until the user happened to click something, every command that
        // works from the focus acted on whichever monitor enumerated first. On
        // a desk where that is a second screen with nothing on it, a focus or
        // move binding pressed straight after a start did nothing at all.
        //
        // `window_focused` is the same path a real foreground event takes, and
        // it deliberately does not ask Windows for the foreground back,
        // because the window already has it.
        if let Some(foreground) = wm.platform.foreground_window() {
            wm.window_focused(foreground);
        }
        wm.retile();
        Ok(wm)
    }

    /// Hands the mouse tracker over so `focus-follows-mouse` can toggle it.
    pub fn attach_mouse_tracker(&mut self, tracker: crate::events::mouse::MouseTracker) {
        tracker.set_enabled(self.core.focus_follows_mouse.is_some());
        self.mouse = Some(tracker);
    }

    /// Reads the hotkey file and installs the keyboard hook.
    ///
    /// Failing to install the hook is not fatal. A window manager that refuses
    /// to start because a key could not be bound would leave the user with an
    /// untiled desktop over something `mochic` can still do by hand.
    pub fn start_hotkeys(&mut self, path: PathBuf, candidates: Vec<PathBuf>) {
        let bindings = self.load_hotkey_file(path, candidates);
        let started = HotkeyDaemon::start(self.tx.clone(), bindings);
        self.take_hook(started);
    }

    /// Reads the hotkey file for `mochic hotkeys` and hands back what to bind.
    fn load_hotkey_file(
        &mut self,
        path: PathBuf,
        candidates: Vec<PathBuf>,
    ) -> mochi_hotkey::Bindings {
        let (bindings, errors) = config::load_hotkeys(&path);
        self.hotkey_rows = rows_of(&bindings);
        self.hotkey_errors = errors;
        self.hotkey_path = Some(path);
        self.hotkey_candidates = candidates;
        bindings
    }

    /// Keeps the hook that came up, or logs that it did not.
    fn take_hook(&mut self, started: Result<HotkeyDaemon>) {
        match started {
            Ok(daemon) => self.hotkeys = Some(daemon),
            Err(e) => {
                tracing::error!(error = %e, "no keyboard hook, Mochi binds no keys");
                self.no_hook = NoHook::Failed;
            }
        }
    }

    /// Re-reads the hotkey file and hands the bindings to the hook thread.
    ///
    /// Gives back the reason when the file is there and no key could be read from it.
    pub fn reload_hotkeys(&mut self) -> Option<String> {
        let mut path = self.hotkey_path.clone()?;
        let found = hotkey_file_now(&path, &self.hotkey_candidates);
        if found != path {
            tracing::info!(
                from = %path.display(),
                to = %found.display(),
                "the hotkey file is under its other name now"
            );
            path = found;
            self.hotkey_path = Some(path.clone());
        }
        let (bindings, errors, unreadable) = match config::try_load_hotkeys(&path) {
            Ok((bindings, errors)) => (bindings, errors, None),
            Err(message) => (config::way_out(), vec![message.clone()], Some(message)),
        };
        self.hotkey_rows = rows_of(&bindings);
        self.hotkey_errors = errors;

        // Game mode admits exactly one action, so a file saved without a
        // binding for it leaves every key swallowed and nothing able to lift
        // the suspension. That is not a hypothetical moment: it is exactly when
        // somebody is editing their bindings, and the file is reloaded the
        // instant they save. The keyboard is not Mochi's to keep.
        let can_leave = bindings.iter().any(|binding| {
            matches!(
                binding.action,
                mochi_hotkey::Action::Command(Command::ToggleGameMode)
            )
        });

        if let Some(hotkeys) = self.hotkeys.as_mut() {
            hotkeys.replace(bindings);
        }

        let stuck = self
            .hotkeys
            .as_ref()
            .is_some_and(|hotkeys| hotkeys.gate() == Gate::GameMode)
            && !can_leave;
        if stuck {
            tracing::warn!(
                "the reloaded hotkey file has no binding for toggle-game-mode, so game \
                 mode would have no way out; leaving it"
            );
            let _ = self.leave_game_mode("the reloaded file cannot toggle it");
            if let Some(hotkeys) = self.hotkeys.as_mut() {
                hotkeys.set_gate(Gate::All);
            }
        }
        unreadable
    }

    /// Whether the window the user is actually looking at is one Mochi owns.
    fn foreground_is_managed(&self) -> bool {
        self.foreground
            .or_else(|| self.platform.foreground_window())
            .is_some_and(|hwnd| self.core.is_managed(window_id(hwnd)))
    }

    /// Whether a change to `path` is a change to the hotkey file.
    ///
    /// Not equality with the path in hand. The watcher reports the name it was
    /// started on for the rest of the session, while `reload_hotkeys` moves
    /// `hotkey_path` to the other accepted name the moment the file is renamed
    /// to it. Comparing the two means that after exactly one rename every
    /// later save of the hotkey file is mistaken for a change to `mochi.json`,
    /// which reloads the configuration: the bindings never get re-read, and
    /// the reload throws away the rules and layouts a command had set.
    fn is_the_hotkey_file(&self, path: &std::path::Path) -> bool {
        if self.hotkey_path.as_deref() == Some(path) {
            return true;
        }
        // Only when the path was found rather than named; `--hotkeys` means
        // that file, and nothing else counts as the hotkey file.
        self.hotkey_candidates.iter().any(|name| name == path)
    }

    /// The hotkey file this daemon watches, if it binds keys at all.
    pub fn hotkey_path(&self) -> Option<&std::path::Path> {
        self.hotkey_path.as_deref()
    }

    /// Removes the keyboard hook.
    ///
    /// Called the moment the loop stops rather than left to the drop at the end
    /// of `main`: between those two points nothing reads the channel, and a
    /// bound key would be swallowed for a shutdown that can no longer act on it.
    pub fn stop_hotkeys(&mut self) {
        if let Some(mut hotkeys) = self.hotkeys.take() {
            hotkeys.stop();
        }
    }

    /// A sender for producers that are created after the manager.
    pub fn sender(&self) -> EventSender {
        self.tx.clone()
    }

    /// The windows Mochi has taken off screen, and therefore owes the user back.
    ///
    /// [`WindowManager::restore_all`] and the panic hook read it, which is why
    /// it is an `Arc<Mutex<..>>` rather than a plain field.
    pub fn hidden(&self) -> Arc<Mutex<Hidden>> {
        Arc::clone(&self.hidden)
    }

    /// Installs the restore hook that runs on panic and on the way out.
    pub fn install_restore_hook(&self) {
        let platform = Arc::clone(&self.platform);
        let hidden = Arc::clone(&self.hidden);
        crate::safety::set_restore_hook(move || restore(platform.as_ref(), &hidden));
    }

    /// Runs until a `stop` command or a closed channel.
    ///
    /// # Errors
    ///
    /// Never today; the result keeps the shutdown path in `main` uniform.
    pub fn run(&mut self) -> Result<()> {
        tracing::info!(
            platform = self.platform.name(),
            monitors = self.core.monitors().len(),
            windows = self.core.all_window_ids().count(),
            classes = ?self.manage_classes,
            "mochi is up"
        );

        while let Ok(event) = self.rx.recv() {
            if self.on_event(event) == Flow::Stop {
                break;
            }
        }
        // Nothing reads the channel past here: letting go of it drops queued replies and refuses later sends.
        self.rx = std::sync::mpsc::channel().1;

        // Stopping puts moving windows at their target and faded ones back.
        let on_screen = self.core.visible_window_ids().into_iter().map(handle);
        self.ask(
            on_screen
                .chain(self.visuals.faded())
                .collect::<BTreeSet<_>>(),
        );
        self.visuals.stop();
        self.subscribers
            .notify(Notification::new(NotificationEvent::Stop));
        tracing::info!("the event loop has ended");
        Ok(())
    }

    /// Where every managed window actually is, read off the desktop.
    ///
    /// The model holds no rectangle, so `mochic state` could only ever report
    /// the tile a window was ASSIGNED. That reads as perfectly placed for the
    /// one case somebody is running the command to diagnose: a window that
    /// could not be moved, could not be uncloaked, or simply ignored the
    /// rectangle it was handed. This is measured, so the two can be compared.
    ///
    /// A window that cannot be read is left out rather than guessed at; that
    /// is what one which has just died looks like.
    fn on_screen(&self) -> crate::state::OnScreen {
        self.core
            .all_window_ids()
            .filter_map(|id| {
                let hwnd = handle(id);
                let info = self.platform.window_info(hwnd).ok()?;
                Some((
                    id.get(),
                    (info.visible_frame(), info.visible && !info.cloaked),
                ))
            })
            .collect()
    }

    /// The tiling model, for tests and for `mochic state`.
    pub fn state(&self) -> &CoreState {
        &self.core
    }

    /// The daemon facts around the model.
    pub fn session(&self) -> &State {
        &self.session
    }

    // -----------------------------------------------------------------
    // startup
    // -----------------------------------------------------------------

    /// Reads `mochi.json`, applies it to the model and remembers the routing.
    ///
    /// Answers why the application rules file is not in use; the rest of the configuration still applies.
    ///
    /// # Errors
    ///
    /// When the file is there and does not parse. The previous configuration
    /// is kept, and the caller has to say so rather than report success for a
    /// file nothing was read from.
    fn load_config(&mut self) -> Result<Option<String>> {
        let path = self.session.config_path.clone();
        let mut loaded = match config::load(&path) {
            Ok(loaded) => loaded,
            Err(e) => {
                // `{e:#}` keeps the cause after the context, which is where
                // the line and column of the mistake are.
                tracing::error!(path = %path.display(), error = %format!("{e:#}"), "keeping the previous configuration");
                return Err(e);
            }
        };

        self.app_rules_read = loaded.keep_last_read(self.app_rules_read.take());
        self.app_rules_problem = loaded.app_problem_text();
        if let Some(problem) = &self.app_rules_problem {
            tracing::warn!("{problem}");
        }
        loaded.config.apply_to(&mut self.core);
        self.core.rules.extend(loaded.app_rules);
        // After the file and the community list, so a rule the user typed still
        // wins the same arguments it won before the reload.
        for (decision, rule) in std::mem::take(&mut self.added_rules) {
            self.push_rule(decision, rule.clone());
            self.added_rules.push((decision, rule));
        }
        for broken in self.core.rules.drop_invalid() {
            tracing::warn!(error = %broken, "a rule was dropped");
        }
        self.session.settings.apply(&loaded.config);
        // Not a plain replace. `Settings::apply` is deliberately sticky: a key
        // the file does not mention keeps whatever a `mochic` command set. The
        // managers are built from this second copy, so replacing it wholesale
        // made the two disagree permanently, and they are meant to be the same
        // answer. `mochic state` would go on reporting transparency that had
        // just been switched off underneath it, and the next toggle would read
        // the stale value and write the state it was already in.
        self.visual_config = keeping_visuals(loaded.config.clone(), &self.visual_config);
        for lost in &mut self.lost {
            lost.stale = true;
        }
        self.ask(self.visuals.faded());
        self.visuals.set_settings(&self.visual_config);
        self.session.app_config_path.clone_from(&loaded.app_path);
        // Only `mochic start` can act on this key; here it is written down so
        // that `state` and `doctor` can say what the file asks for and what
        // the process got.
        self.session.elevated_configured = loaded.config.elevated.unwrap_or(false);
        if self.session.elevated_configured && !self.session.elevated {
            tracing::warn!(
                "the configuration asks for administrator rights and this daemon runs without them: stop it and start it again with mochic start"
            );
        }

        self.workspace_rules = Self::routing(&loaded.config, &self.core);
        // Same reasoning as the rules above: the file's list replaces this one
        // wholesale, so what a command added has to be put back.
        let added = self.added_rules_now();
        self.workspace_rules.extend(added);
        self.set_scratchpads(loaded.config.scratchpads.clone().unwrap_or_default());

        if let Some(mouse) = &self.mouse {
            mouse.set_enabled(self.core.focus_follows_mouse.is_some());
        }

        tracing::info!(
            path = %path.display(),
            present = loaded.present,
            rules = self.core.rules.len(),
            workspace_rules = self.workspace_rules.len(),
            padding = self.core.default_workspace_padding,
            "configuration applied"
        );
        Ok(self.app_rules_problem.clone())
    }

    /// The configured workspace rules, resolved against the monitors there
    /// are right now.
    ///
    /// A rule names the monitor by the `monitors` entry it is written under,
    /// and which monitor that entry configures depends on what is attached,
    /// so the answer goes stale on every display change.
    fn routing(config: &Config, core: &CoreState) -> Vec<WorkspaceRule> {
        config
            .workspace_rules(core)
            .into_iter()
            .map(|(monitor, workspace, rule, initial_only)| WorkspaceRule {
                monitor,
                workspace,
                rule,
                initial_only,
            })
            .collect()
    }

    /// Resolves the configured workspace rules again after the monitors
    /// changed, keeping the ones a command added.
    ///
    /// Without this a rule written for a display that was off when the
    /// configuration was read never came back: the daemon started with the
    /// portrait panel asleep, the panel woke up and got its workspaces, and
    /// the applications routed to it kept opening on the other screen until
    /// the file was saved again. A rule resolved while the panels were
    /// enumerated in a different order pointed at the wrong one.
    fn reroute_after_display_change(&mut self) {
        self.workspace_rules = Self::routing(&self.visual_config, &self.core);
        let added = self.added_rules_now();
        self.workspace_rules.extend(added);
    }

    /// The rules a command added, each pointed at the index its screen has
    /// now. A rule whose screen is not attached is left out until it is back,
    /// rather than sent to whichever screen took its old index.
    fn added_rules_now(&self) -> Vec<WorkspaceRule> {
        let monitors = self.core.monitors();
        self.added_workspace_rules
            .iter()
            .filter_map(|added| {
                let at = monitors
                    .iter()
                    .position(|m| !added.device.is_empty() && m.device == added.device)
                    .or_else(|| monitors.iter().position(|m| m.size == added.size));
                if at.is_none() {
                    tracing::info!(device = %added.device, "a rule added for a screen that is not attached waits for it");
                }
                at.map(|monitor| WorkspaceRule { monitor, ..added.rule.clone() })
            })
            .collect()
    }

    /// Takes over every window that is already on the desktop.
    fn adopt_existing_windows(&mut self) {
        let Ok(windows) = self.platform.windows() else {
            tracing::error!("could not enumerate the windows, managing nothing");
            return;
        };
        self.adopting = true;
        for info in windows {
            let Some(info) = self.uncloak_stale(info) else {
                continue;
            };
            if !self.is_candidate(&info) || self.put_away_by_user(&info) {
                continue;
            }
            self.manage(&info);
        }
        self.adopting = false;
    }

    /// Uncloaks a window that is only unmanageable because it is cloaked.
    ///
    /// A daemon that was killed with `taskkill /F` never ran its restore hook,
    /// so its windows are still cloaked: invisible, out of Alt-Tab and out of
    /// reach. The next start has to give them back, and startup is the only
    /// moment where a cloaked window can safely be assumed to be Mochi's doing
    /// rather than a live virtual desktop switch.
    ///
    /// Returns the window as it looks after the uncloak, or `None` when it was
    /// left alone.
    fn uncloak_stale(&self, info: WindowInfo) -> Option<WindowInfo> {
        let allow_tool = self.class_is_forced(&info.class);
        if !self.manage_classes.is_empty() && !allow_tool {
            return Some(info);
        }
        if is_manageable_with(&info, allow_tool) != Err(Unmanageable::Cloaked) {
            return Some(info);
        }
        // Windows cloaks a suspended UWP app itself, so a cloaked frame window
        // is no evidence that a previous session hid it. Uncloaking it would
        // drag every app the user closed back onto the desktop on every start.
        // The UWP windows Mochi really did hide come back through the off
        // screen record, which knows instead of guessing.
        if info.class.eq_ignore_ascii_case(FRAME_WINDOW_CLASS) {
            tracing::debug!(
                hwnd = %info.hwnd,
                title = %info.title,
                "leaving a cloaked UWP window alone, Windows suspends them like this"
            );
            return Some(info);
        }

        // Would it be a window Mochi manages once it is visible again?
        let mut probe = info.clone();
        probe.cloaked = false;
        if is_manageable_with(&probe, allow_tool).is_err() || self.rules_say_ignore(&probe) {
            return Some(info);
        }

        tracing::warn!(
            hwnd = %info.hwnd,
            title = %info.title,
            "uncloaking a window a previous session left hidden"
        );
        if let Err(e) = self.platform.set_cloaked(info.hwnd, false) {
            tracing::error!(hwnd = %info.hwnd, error = %e, "could not uncloak");
            return Some(info);
        }
        self.platform.window_info(info.hwnd).ok().or(Some(probe))
    }

    // -----------------------------------------------------------------
    // manageability
    // -----------------------------------------------------------------

    fn class_is_forced(&self, class: &str) -> bool {
        self.manage_classes
            .iter()
            .any(|forced| forced.eq_ignore_ascii_case(class))
    }

    fn rules_say_ignore(&self, info: &WindowInfo) -> bool {
        // The whole ladder, not the ignore list alone: a rule file drops a
        // broad class and then names the one window it wants back, and asking
        // only the ignore half would leave that window behind here even though
        // every other path rescues it.
        self.core.rules.decide(&rule_info(info)) == RuleDecision::Ignore
    }

    /// Whether Mochi may take this window, before the user's rules are asked.
    ///
    /// With `--manage-class` the answer is no for every class that was not
    /// named, which is what makes an end-to-end run safe on a desktop that is
    /// already being managed by something else.
    fn is_candidate(&self, info: &WindowInfo) -> bool {
        !self.unmanaged_by_user.contains(&info.hwnd) && self.could_manage(info)
    }

    /// Whether the user has this window minimized on the taskbar.
    ///
    /// A window Mochi minimized to hide a workspace is not the user's doing
    /// and keeps its claim to a tile; the hidden record knows which those are.
    fn put_away_by_user(&self, info: &WindowInfo) -> bool {
        info.minimized && !self.we_hid(info.hwnd)
    }

    /// [`Self::is_candidate`] without the user's `unmanage`, which keeps a
    /// window out of the layout but not out of a scratchpad's reach.
    fn could_manage(&self, info: &WindowInfo) -> bool {
        if !self.manage_classes.is_empty() {
            return self.class_is_forced(&info.class) && is_manageable_with(info, true).is_ok();
        }
        match is_manageable_with(info, false) {
            Ok(()) => true,
            // A `manage_rules` entry may overrule the soft verdicts, never the
            // ones that describe a window nothing could tile.
            Err(reason) => {
                reason.is_overridable() && self.core.rules.should_manage(&rule_info(info))
            }
        }
    }

    // -----------------------------------------------------------------
    // the model
    // -----------------------------------------------------------------

    /// Adds a window to the model, obeying the rules and the workspace routing.
    fn manage(&mut self, info: &WindowInfo) {
        // Before any rule or route: a scratchpad window never takes a tile,
        // and the window a scratchpad command was started for is claimed the
        // moment it shows up rather than tiled and then pulled out again.
        if self.scratchpad_holding(info.hwnd).is_some() || self.claim_for_waiting_scratchpad(info) {
            return;
        }
        let window = core_window(info);
        if self.core.rules.decide(&window.info()) == RuleDecision::Ignore {
            tracing::debug!(hwnd = %info.hwnd, title = %info.title, "an ignore rule matched");
            return;
        }
        // Asked before the window joins the model, so its very first tile
        // already leaves it the room it accepts, rather than handing it one
        // it spills out of and laying the workspace out a second time.
        let window = window.with_min_size(self.platform.min_size(info.hwnd));

        let slow = self.core.rules.is_slow(&window.info());
        let (monitor, workspace) = self.destination(info, &window);
        self.homeward.remove(&info.hwnd);
        let before = self.focus();
        match self.core.add_window_to(monitor, workspace, window) {
            Ok(mut changes) => {
                self.routed.insert(info.hwnd);
                // Back in the layout, so a later minimize must read as the user's even without a restore event.
                self.minimized.remove(&info.hwnd);
                if self.floats_for_life.contains(&info.hwnd) {
                    self.float_for_life(info.hwnd);
                }
                // Before the changes are applied: a window that appears
                // fullscreen joins the model with its monitor held, rather than
                // being pulled into a tile first and let go of after.
                self.follow_fullscreen(info.hwnd);
                self.note_arrival(info.hwnd);
                // Floating it can have brought it into view after this change set was made.
                let shown = self.core.visible_window_ids();
                changes.hide.retain(|id| !shown.contains(id));
                tracing::info!(
                    hwnd = %info.hwnd,
                    title = %info.title,
                    exe = %info.exe,
                    monitor,
                    workspace,
                    "managing"
                );
                self.notify(NotificationEvent::Manage {
                    window: window_ref(info),
                });
                self.apply_changes(changes);
                self.announce(before);
                if slow {
                    self.defer_retile(info.hwnd);
                }
                // A UWP window belongs to the frame host until the application
                // inside it has created its own child window, and that is what
                // the real process is read from. Asked too early there is no
                // child yet, so the window was judged as
                // ApplicationFrameHost.exe: every `exe` and `path` rule written
                // for the real application missed it, an ignore rule for it
                // never fired, and nothing ever asked again. The slow
                // application list cannot help, because it is consulted here,
                // after the window has already been judged.
                if crate::platform::is_frame_host(&info.exe) {
                    self.defer_recheck(info.hwnd);
                }
            }
            Err(e) => tracing::warn!(hwnd = %info.hwnd, error = %e, "could not manage a window"),
        }
    }

    /// Asks for this window to be read and judged again a beat from now.
    ///
    /// A synthetic rename, because `window_renamed` is already exactly the
    /// right thing: it re-reads the window from the desktop and puts the fresh
    /// identity back through the rules, which is what a window judged on a half
    /// built identity needs. It fires at most once per window, scheduled where
    /// the window is first managed, so there is no way for it to loop.
    ///
    /// On its own thread for the same reason as the deferred retile below: the
    /// loop owns every piece of state and must never sleep.
    fn defer_recheck(&self, hwnd: Hwnd) {
        tracing::debug!(%hwnd, "judged on the frame host, asking again in a moment");
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            std::thread::sleep(SLOW_APPLICATION_SETTLE);
            let _ = tx.send(Event::Window {
                kind: WindowEventKind::NameChange,
                hwnd,
            });
        });
    }

    /// Asks for a second layout pass a beat from now.
    ///
    /// `slow_application_identifiers` names the applications whose window is
    /// not ready to be positioned at the moment it appears; the first placement
    /// lands on a window that then resizes itself out of its tile. The loop
    /// owns every piece of state and is the only thread that may touch it, so
    /// it must not sleep: waiting here would freeze the keyboard, the IPC
    /// server and every other window for as long as the slowest application
    /// takes to draw itself. The wait happens on a thread of its own and comes
    /// back as the same `retile` a user could have typed.
    fn defer_retile(&self, hwnd: Hwnd) {
        tracing::debug!(%hwnd, "a slow application was given a second layout pass");
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            std::thread::sleep(SLOW_APPLICATION_SETTLE);
            let (reply, answer) = crate::events::Reply::channel();
            if tx.send(Event::command(Command::Retile, reply)).is_err() {
                // The loop has ended; there is nothing left to retile.
                return;
            }
            // Holding the answer until the loop has handled the command keeps
            // it from logging a client that hung up on its own retile.
            let _ = answer.recv();
        });
    }

    /// Which workspace a new window belongs on.
    ///
    /// A `workspace_rules` match wins. Without one the window stays on the
    /// monitor Windows put it on, which is far less surprising than dragging
    /// everything onto whatever monitor happens to be focused.
    fn destination(&self, info: &WindowInfo, window: &Window) -> (usize, usize) {
        if let Some(routed) = self.routed_by_rule(info, window) {
            return routed;
        }
        if let Some((Onto::Ring(monitor), workspace)) = self.homeward.get(&info.hwnd)
            && self.core.workspace(*monitor, *workspace).is_ok()
        {
            return (*monitor, *workspace);
        }

        let monitor = info
            .monitor
            .and_then(|id| self.core.monitor_idx_for_id(id.0))
            .unwrap_or_else(|| self.core.focused_monitor_idx());
        let workspace = self
            .core
            .monitors()
            .get(monitor)
            .map_or(0, Monitor::focused_workspace_idx);
        (monitor, workspace)
    }

    /// The workspace a `workspace_rules` entry asks for, if one matches.
    ///
    /// Only the rule half of [`WindowManager::destination`]: the fallback
    /// there is "wherever the window already is", which is an answer, not a
    /// match, and a caller that moves a window has to be able to tell the two
    /// apart.
    fn routed_by_rule(&self, info: &WindowInfo, window: &Window) -> Option<(usize, usize)> {
        let rule_info = window.info();
        for rule in &self.workspace_rules {
            if rule.initial_only && self.routed.contains(&info.hwnd) {
                continue;
            }
            if rule.rule.matches(&rule_info)
                && self.core.workspace(rule.monitor, rule.workspace).is_ok()
            {
                return Some((rule.monitor, rule.workspace));
            }
        }
        None
    }

    /// Lets go of every window Windows has started refusing.
    ///
    /// A window Mochi may not move cannot be tiled, and the refusal is only
    /// ever discovered by trying, deep inside a layout pass and usually on the
    /// animation thread, where there is no model to change. This is where the
    /// model catches up: every event drains the platform's list first, so a
    /// window that turns out to be out of reach loses its tile on the next
    /// thing that happens rather than keeping an empty one until it closes.
    fn drop_unreachable_windows(&mut self) {
        for hwnd in self.platform.take_unreachable() {
            self.unmanage(hwnd, "out of reach");
        }
    }

    /// Lets go of every managed window that has been given the `NoTiling`
    /// property since Mochi took it.
    ///
    /// The property can be set the instant after a window appears, by which
    /// time Mochi may already have tiled it, and setting it raises no event.
    /// So every managed window is asked on every event, hidden workspaces
    /// included: a window Mochi cloaked has to be uncloaked as it leaves,
    /// which `unmanage` does. The drag path is no exception, because a move
    /// by whoever marked the window is often the first event that follows,
    /// and handling it while the window is still managed pulls it back into
    /// its tile. One property read per window.
    ///
    /// A scratchpad's window is let go the same way: put back on screen if
    /// Mochi hid it, and neither summoned nor given back to the layout again.
    fn drop_marked_windows(&mut self) {
        let marked: Vec<Hwnd> = self
            .core
            .all_window_ids()
            .map(handle)
            .filter(|hwnd| self.platform.no_tiling(*hwnd))
            .collect();
        for hwnd in marked {
            self.unmanage(hwnd, "marked no tiling");
        }
        let mut released = false;
        for index in 0..self.scratchpads.len() {
            let Some(hwnd) = self.scratchpads[index].hwnd else {
                continue;
            };
            if !self.platform.no_tiling(hwnd) {
                continue;
            }
            tracing::info!(%hwnd, name = %self.scratchpads[index].config.name, "scratchpad window marked no tiling, letting go");
            self.scratchpads[index].hwnd = None;
            if self.we_hid(hwnd) {
                self.show_window(hwnd);
            }
            // Kept when it refused to come back; see `unmanage`.
            if !self.we_hid(hwnd) || self.platform.window_info(hwnd).is_err() {
                record(&self.hidden).show(hwnd);
            }
            released = true;
        }
        if released {
            self.draw_visuals();
        }
    }

    /// Lets go of a window that has gone off screen without Mochi hiding it.
    ///
    /// Mochi drops a managed window when it is told the cloak or the hide
    /// happened. That notice can be missed: it arrives while the daemon is
    /// starting, or something takes the window away in a manner that raises no
    /// event Mochi is watching. The model then holds a tile for a window
    /// nobody can see, the layout goes on reserving its share of the screen,
    /// and the desktop shows the remaining windows squeezed around a hole.
    ///
    /// Seen on a real desktop: three windows tiled as a half and two quarters
    /// with one quarter empty, because a shell-cloaked window still held it.
    /// `restore-windows` could not help, because Mochi had no record of hiding
    /// it and it was not Mochi that had.
    ///
    /// Only the windows that are supposed to be on screen are asked about,
    /// which is the focused workspace of each monitor, and the question is two
    /// flag reads. A window Mochi hid itself is skipped: that one is off
    /// screen on purpose and is written down.
    ///
    /// A minimized window is let go of the same way. It still counts as visible
    /// to Windows, and its event can be missed like any other.
    fn drop_vanished_windows(&mut self) {
        self.confirm_returns();
        self.follow_returns();
        let watched: Vec<Hwnd> = self
            .core
            .visible_window_ids()
            .into_iter()
            .map(handle)
            .filter(|hwnd| !self.we_hid(*hwnd) && !self.minimized.contains(hwnd))
            .collect();
        let (on_screen, vanished): (Vec<Hwnd>, Vec<Hwnd>) = watched
            .into_iter()
            .partition(|hwnd| self.platform.is_on_screen(*hwnd));
        for hwnd in vanished {
            self.unmanage_unseen(hwnd, "off screen, and not by us");
        }
        for hwnd in on_screen {
            if !self.coming_back.contains_key(&hwnd) && self.platform.is_minimized(hwnd) {
                self.let_go_minimized(hwnd, "minimized, and no event said so");
            }
        }
    }

    /// Whether a window is hidden because the model does not show it, and not
    /// only slow to come back.
    fn is_put_away(&self, hwnd: Hwnd) -> bool {
        self.we_hid(hwnd) && !self.core.visible_window_ids().contains(&window_id(hwnd))
    }

    /// Lets go of a minimized window, with the note a reported minimize leaves.
    fn let_go_minimized(&mut self, hwnd: Hwnd, why: &str) {
        self.minimized.insert(hwnd);
        self.leave_down(hwnd);
        self.unmanage_unseen(hwnd, why);
    }

    /// Takes a window the user minimized out of the redraw it is in, whose
    /// restore would raise it again. Not decided by whether it is managed: a
    /// redraw also puts down windows Mochi leaves alone, and owes them back.
    fn leave_down(&mut self, hwnd: Hwnd) {
        for redraw in self.redraws.values_mut() {
            redraw.windows.retain(|other| *other != hwnd);
        }
    }

    /// Whether a restored window is not back yet. One whose minimize has not
    /// reported in may still have both calls in its queue, and reads as up.
    fn is_still_down(&self, hwnd: Hwnd) -> bool {
        self.minimize_unseen.contains(&hwnd) || self.platform.is_minimized(hwnd)
    }

    /// Ends the wait for a window that is back from a minimize.
    fn has_come_back(&mut self, hwnd: Hwnd) {
        // It joined while it still read minimized, which says nothing about
        // the maximize it came back to.
        if self
            .coming_back
            .remove(&hwnd)
            .is_some_and(|back| back.joined)
        {
            self.note_arrival(hwnd);
        }
        // It may have come back to the maximize it was told to leave.
        if let Some(told) = self.arrived_maximized.get_mut(&hwnd) {
            *told = None;
        }
    }

    /// Notes that a window was just restored and may still read minimized.
    ///
    /// `joined` says that this restore is what brought it into the layout.
    fn note_return(&mut self, hwnd: Hwnd, joined: bool) {
        if !self.is_still_down(hwnd) {
            self.has_come_back(hwnd);
            return;
        }
        let joined = joined || self.coming_back.get(&hwnd).is_some_and(|old| old.joined);
        self.coming_back.insert(
            hwnd,
            Return {
                since: std::time::Instant::now(),
                joined,
            },
        );
        self.send_later(DISPLAY_SETTLE, Event::ReturnCheck(hwnd));
    }

    /// Notes that a window joined the layout maximized.
    ///
    /// Nobody pressed its button: it opened that way, or came back so from the
    /// taskbar. It goes to its tile like any other, and only a maximize after
    /// that is a wish of the user. A fullscreen window and a floating one stay
    /// as they are.
    fn note_arrival(&mut self, hwnd: Hwnd) {
        let id = window_id(hwnd);
        if self.is_on_tiled_workspace(id)
            && !self.is_floating(id)
            && !self.fullscreen.contains_key(&hwnd)
            && self.platform.is_maximized(hwnd)
        {
            self.arrived_maximized.insert(hwnd, None);
            self.released.remove(&hwnd);
        }
    }

    /// Whether a window is managed and its workspace has tiling switched on.
    fn is_on_tiled_workspace(&self, id: WindowId) -> bool {
        self.core
            .locate_window(id)
            .and_then(|(monitor, workspace)| self.core.workspace(monitor, workspace).ok())
            .is_some_and(|workspace| workspace.tile)
    }

    /// How to take a window out of its maximize, and whether it is in front. A
    /// restore activates, and one behind the window being typed in must not
    /// take the keyboard for it.
    fn restore_state(&self, hwnd: Hwnd) -> (ShowState, bool) {
        if self.platform.foreground_window() == Some(hwnd) {
            (ShowState::Restore, true)
        } else {
            (ShowState::RestoreNoActivate, false)
        }
    }

    /// Takes the windows that arrived maximized out of it, each once its place
    /// is laid out. Returns the workspaces that now have to be laid out.
    fn restore_arrivals(&mut self) -> Vec<WorkspaceRef> {
        let waiting: Vec<Hwnd> = self
            .arrived_maximized
            .iter()
            .filter(|(hwnd, told)| {
                told.is_none()
                    && !self.we_hid(**hwnd)
                    && !self.minimized.contains(hwnd)
                    && !self.coming_back.contains_key(hwnd)
            })
            .map(|(hwnd, _)| *hwnd)
            .collect();
        let mut touched = Vec::new();
        for hwnd in waiting {
            let Some((monitor, workspace)) = self.core.locate_window(window_id(hwnd)) else {
                self.arrived_maximized.remove(&hwnd);
                continue;
            };
            // A floating one whose maximize the model let go of needs no tile.
            let floats = self.released.contains(&hwnd) && self.is_floating(window_id(hwnd));
            if floats && self.fullscreen.contains_key(&hwnd) {
                continue;
            }
            // Switched off since: no tile will come, so its maximize counts.
            if !floats && !self.is_on_tiled_workspace(window_id(hwnd)) {
                self.arrived_maximized.remove(&hwnd);
                continue;
            }
            if !floats
                && !self
                    .placements_for(monitor, workspace)
                    .iter()
                    .any(|(other, _)| *other == hwnd)
            {
                continue;
            }
            self.ask([hwnd]);
            let (state, in_front) = self.restore_state(hwnd);
            if let Err(e) = self.platform.show(hwnd, state) {
                tracing::debug!(%hwnd, error = %e, "could not take a window out of its maximize");
            }
            let told = Told {
                at: std::time::Instant::now(),
                in_front,
            };
            self.arrived_maximized.insert(hwnd, Some(told));
            self.send_later(DISPLAY_SETTLE, Event::ReturnCheck(hwnd));
            let target = WorkspaceRef::new(monitor, workspace);
            if !floats && !touched.contains(&target) {
                touched.push(target);
            }
        }
        touched
    }

    /// Whether a window that arrived maximized has not left that state yet, so
    /// that how it reads is nobody's wish.
    fn is_arriving(&mut self, hwnd: Hwnd) -> bool {
        if !self.arrived_maximized.contains_key(&hwnd) {
            return false;
        }
        // A minimized one reads as neither, whoever minimized it.
        if self.we_hid(hwnd)
            || self.minimized.contains(&hwnd)
            || self.coming_back.contains_key(&hwnd)
            || self.is_still_down(hwnd)
            || self.platform.is_maximized(hwnd)
        {
            return true;
        }
        self.arrived_maximized.remove(&hwnd);
        false
    }

    /// Whether a window had its time to do what it was told and has not. One
    /// whose program does not answer has not been asked yet.
    fn is_overdue(&mut self, hwnd: Hwnd, since: std::time::Instant) -> bool {
        if since.elapsed() < DISPLAY_SETTLE {
            return false;
        }
        let asked_lately = self
            .asked_again
            .is_some_and(|at| at.elapsed() < MIN_SIZE_SETTLE);
        if self.platform.is_silent(hwnd) && asked_lately {
            return false;
        }
        self.platform.ask(&[hwnd]);
        if self.platform.is_silent(hwnd) {
            self.asked_again = Some(std::time::Instant::now());
            return false;
        }
        !self.platform.is_behind(hwnd)
    }

    /// Looks after the windows that were told to come back or to leave a
    /// maximize: what they did, and what to do about those that did not.
    fn follow_returns(&mut self) {
        let returns: Vec<(Hwnd, Return)> = self.coming_back.iter().map(|(h, r)| (*h, *r)).collect();
        for (hwnd, back) in returns {
            // Shown again, it is waited for again.
            if self.is_put_away(hwnd) {
                continue;
            }
            if !self.is_still_down(hwnd) {
                self.has_come_back(hwnd);
                self.lay_out_arrivals();
            } else if self.is_overdue(hwnd, back.since) {
                // Its queue is worked off, so an event still missing was lost.
                self.minimize_unseen.remove(&hwnd);
                if !self.platform.is_minimized(hwnd) {
                    self.has_come_back(hwnd);
                    self.lay_out_arrivals();
                    continue;
                }
                self.coming_back.remove(&hwnd);
                if self.core.is_managed(window_id(hwnd)) {
                    self.let_go_minimized(hwnd, "its restore never happened");
                    // Letting go asks once more, and this time nobody waits.
                    self.coming_back.remove(&hwnd);
                }
            }
        }

        self.follow_arrivals();
    }

    /// Follows a window that arrived maximized and refused to leave it.
    ///
    /// Only the focused window can be maximized in the model, so one that
    /// refused behind another waits until it is in front.
    fn follow_arrivals(&mut self) {
        // Paused, the model would not take it, and nobody would ask again.
        if self.core.is_paused {
            return;
        }
        let Some(hwnd) = self.core.focused_window_id().map(handle) else {
            return;
        };
        let Some(Some(told)) = self.arrived_maximized.get(&hwnd).copied() else {
            return;
        };
        if !self.is_arriving(hwnd)
            || !self.platform.is_maximized(hwnd)
            || !self.is_overdue(hwnd, told.at)
        {
            return;
        }
        // The restore it got behind another window is the weaker one.
        if !told.in_front && self.platform.foreground_window() == Some(hwnd) {
            self.arrived_maximized.insert(hwnd, None);
            self.lay_out_arrivals();
            return;
        }
        self.arrived_maximized.remove(&hwnd);
        self.follow_external_maximize(hwnd);
    }

    /// Gives the windows that arrived maximized their tiles, outside a change.
    fn lay_out_arrivals(&mut self) {
        if self.core.is_paused {
            return;
        }
        let touched = self.restore_arrivals();
        if !touched.is_empty() {
            for target in touched {
                self.apply_workspace(target.monitor, target.workspace);
            }
            self.draw();
        }
    }

    /// Clears the record of windows whose program did not answer when they were
    /// shown, once they are back on screen.
    ///
    /// Until then the record names them, so they keep their place in the layout
    /// and `stop` still knows about them. A cloak is left out: undoing one never
    /// waits for the program.
    fn confirm_returns(&mut self) {
        let mut shown: BTreeSet<Hwnd> = self
            .core
            .visible_window_ids()
            .into_iter()
            .map(handle)
            .collect();
        shown.extend(self.returning.iter().copied());
        let mut found = false;
        for hwnd in shown {
            let posted = matches!(
                record(&self.hidden).behaviour_of(hwnd),
                Some(HidingBehaviour::Hide | HidingBehaviour::Minimize)
            );
            if !posted {
                self.returning.remove(&hwnd);
                continue;
            }
            let on_screen = self
                .platform
                .window_info(hwnd)
                .is_ok_and(|info| info.visible && !info.minimized);
            // A frozen program costs a wait each time it is asked, and this
            // runs for every event.
            let asked_lately = self
                .asked_again
                .is_some_and(|at| at.elapsed() < MIN_SIZE_SETTLE);
            if !on_screen || (self.platform.is_silent(hwnd) && asked_lately) {
                continue;
            }
            // Visible is not back while a hide may still wait in its queue.
            self.platform.ask(&[hwnd]);
            if self.platform.is_silent(hwnd) {
                self.asked_again = Some(std::time::Instant::now());
            }
            if !self.platform.is_behind(hwnd) {
                record(&self.hidden).show(hwnd);
                self.returning.remove(&hwnd);
                found = true;
            }
        }
        // One of them may have arrived maximized and been passed over so far.
        if found {
            self.lay_out_arrivals();
        }
    }

    /// Drops a window from the model, whatever the reason.
    fn unmanage(&mut self, hwnd: Hwnd, why: &str) {
        self.let_go(hwnd, why, false);
    }

    /// Drops a window whose leaving no event reported. The user may have gone
    /// on to another window since, which then keeps the keyboard.
    fn unmanage_unseen(&mut self, hwnd: Hwnd, why: &str) {
        self.let_go(hwnd, why, true);
    }

    fn let_go(&mut self, hwnd: Hwnd, why: &str, unseen: bool) {
        self.minimize_unseen.remove(&hwnd);
        self.coming_back.remove(&hwnd);
        self.arrived_maximized.remove(&hwnd);
        self.released.remove(&hwnd);
        let id = window_id(hwnd);
        // Before the lookup, because the foreground is cached for every window
        // that takes it, managed or not. A window Mochi never managed can be
        // the foreground, and when it died the lookup below returned early and
        // left its handle here for good: Windows reuses handle values, and
        // `focus_hwnd` refuses a handle it believes is already focused, so the
        // next window to inherit it could never be given the foreground.
        if self.foreground == Some(hwnd) {
            self.foreground = None;
        }
        // Before the removal, so the retile it triggers places the monitor.
        self.release_fullscreen(hwnd, why);
        // Only a minimized one comes back to finish what it was doing.
        if !self.platform.window_info(hwnd).is_ok_and(|w| w.minimized) {
            self.homes.remove(&hwnd);
        }
        let Some(window) = self.core.window(id).cloned() else {
            return;
        };
        tracing::info!(%hwnd, title = %window.title, why, "unmanaging");

        // A window Mochi is hiding has to be put back before it is forgotten.
        // Dropping the record without uncloaking leaves the window invisible,
        // out of the model and out of the restore record at the same moment:
        // nothing is left that knows it exists, `mochic stop` cannot bring it
        // back, and neither can the next start. Any reason at all gets here
        // while a workspace is hidden, a minimize the user made, a cloak from
        // a virtual desktop switch, a rule that changed under it.
        //
        // A window that is gone is the one exception: there is nothing to
        // uncloak and the call would only fail loudly.
        //
        // One whose restore never happened was told already. It is in the
        // taskbar and stays in the record; telling it again raises it late.
        let was_told =
            unseen && record(&self.hidden).behaviour_of(hwnd) == Some(HidingBehaviour::Minimize);
        if self.we_hid(hwnd) && !was_told && self.platform.window_info(hwnd).is_ok() {
            tracing::debug!(%hwnd, "putting a hidden window back before letting go of it");
            self.show_window(hwnd);
        }

        self.forget_way_home(id);
        let before = self.focus();
        match self.core.remove_window(id) {
            Ok(mut changes) => {
                let user_went_on = unseen
                    && self.platform.foreground_window().is_some_and(|front| {
                        front != hwnd
                            && self.core.is_managed(window_id(front))
                            && !self.we_hid(front)
                            && !self.platform.is_minimized(front)
                    });
                if user_went_on {
                    changes.focus = None;
                    changes.warp_mouse_to = None;
                }
                self.notify(NotificationEvent::Unmanage {
                    window: WindowRef::new(hwnd.as_i64(), window.title, window.exe),
                });
                self.apply_changes(changes);
                self.announce(before);
            }
            Err(e) => tracing::debug!(%hwnd, error = %e, "the window was already gone"),
        }
        // Only a window that is back on screen, or gone, leaves the record. One
        // that refused to come back stays named in it, so `restore-windows`
        // and the next start can still find it, as `restore_stranded_windows`
        // keeps it too.
        if !self.we_hid(hwnd) || self.platform.window_info(hwnd).is_err() {
            record(&self.hidden).show(hwnd);
        }
        // The routing ledger is deliberately *not* cleared here. A user
        // minimize, a virtual desktop cloak and a rule change all end up in
        // `unmanage` with the window still alive, and forgetting that it has
        // been routed once makes `initial_workspace_rules` fire again and
        // teleport it off whatever workspace the user had moved it to. Only a
        // destroyed window leaves the ledger, in `on_window_event`.
    }

    // -----------------------------------------------------------------
    // applying changes
    // -----------------------------------------------------------------

    /// Turns a [`Changes`] from `mochi-core` into calls on real windows.
    ///
    /// The order is the one the change set documents, with `restore` pulled in
    /// front of the retile: a window that is still maximized cannot be given a
    /// tile, and restoring it afterwards would undo the move.
    fn apply_changes(&mut self, mut changes: Changes) {
        if self.adopting {
            changes.focus = None;
            changes.warp_mouse_to = None;
            // Stacked under one taken in, the window with the keyboard stays.
            // The model is pointed back at it and hides the other instead.
            if let Some(front) = self.platform.foreground_window() {
                changes.hide.retain(|id| handle(*id) != front);
            }
        }
        if changes.is_empty() {
            return;
        }
        if self.core.is_paused {
            tracing::debug!("paused, no window was touched");
            return;
        }
        let outer = self.asked.is_some();
        self.asked.get_or_insert_default();
        self.apply_each(&changes);
        if !outer {
            self.asked = None;
        }
    }

    /// The body of [`Self::apply_changes`], one change set.
    fn apply_each(&mut self, changes: &Changes) {
        for id in &changes.hide {
            self.hide_window(handle(*id));
        }
        let mut kept_maximized = false;
        for id in &changes.restore {
            // A restore can take it out of its full screen. It is owed one
            // once it lets go of the screen, or it stays maximized over its tile.
            if self.fullscreen.contains_key(&handle(*id)) {
                self.arrived_maximized.insert(handle(*id), None);
                continue;
            }
            // Put away, as in `finish_redraw`: only under a cloak can it be restored unseen.
            if self.is_put_away(handle(*id))
                && record(&self.hidden).behaviour_of(handle(*id)) != Some(HidingBehaviour::Cloak)
            {
                // A tile is taken out of its maximize once it is back and laid out, a floating one once it is back.
                self.arrived_maximized.insert(handle(*id), None);
                self.released.insert(handle(*id));
                continue;
            }
            self.ask([handle(*id)]);
            let (state, _) = self.restore_state(handle(*id));
            match self.platform.show(handle(*id), state) {
                Ok(()) => self.note_return(handle(*id), false),
                Err(e) => {
                    tracing::debug!(hwnd = %handle(*id), error = %e, "could not restore");
                    // Still maximized, so the model keeps what Windows kept.
                    self.follow_external_maximize(handle(*id));
                    kept_maximized = true;
                }
            }
        }
        // Before the layout: a window that is still maximized takes no tile.
        let mut retiled = changes.retiled.clone();
        for target in self.restore_arrivals() {
            if !retiled.contains(&target) {
                retiled.push(target);
            }
        }
        for target in &retiled {
            self.apply_workspace(target.monitor, target.workspace);
        }
        if !retiled.is_empty() {
            // One pass for the whole desktop, after every workspace in this
            // change set has been placed: the border manager is given the
            // complete set and removes whatever it was not shown, so a pass
            // per monitor would have them deleting each other's borders.
            self.draw();
        }
        for id in &changes.show {
            // Hidden again behind a maximize that stayed.
            if kept_maximized && self.core.is_managed(*id) && self.is_put_away(handle(*id)) {
                continue;
            }
            self.show_window(handle(*id));
        }
        // And the ones that were still hidden above.
        self.lay_out_arrivals();
        for id in &changes.minimize {
            self.ask([handle(*id)]);
            self.minimized.insert(handle(*id));
            if let Err(e) = self.platform.show(handle(*id), ShowState::Minimize) {
                tracing::debug!(hwnd = %handle(*id), error = %e, "could not minimize");
                // Still on screen, so it is back in the layout as after a restore.
                self.window_restored(handle(*id));
            }
        }
        if let Some(id) = changes.maximize {
            self.ask([handle(id)]);
            self.arrived_maximized.remove(&handle(id));
            if let Err(e) = self.platform.show(handle(id), ShowState::Maximize) {
                tracing::debug!(hwnd = %handle(id), error = %e, "could not maximize");
                // Still at its size, so the model lets go of the maximize.
                self.follow_external_maximize(handle(id));
            }
        }
        if let Some(id) = changes.close
            && let Err(e) = self.platform.close(handle(id))
        {
            tracing::debug!(hwnd = %handle(id), error = %e, "could not ask the window to close");
        }
        let mut keyboard_stayed = false;
        if let Some(id) = changes.focus {
            keyboard_stayed = !self.focus_hwnd(handle(id));
            // A pure focus change, moving between containers or windows
            // without a retile, does not appear in `changes.retiled`, so
            // borders and transparency need their own nudge here or they
            // would only ever follow a layout change.
            self.draw();
        } else if self.keyboard_was_left_behind(changes)
            && (self.asked_by_user
                || (self.fullscreen_in_front().is_none() && self.untiled_in_front().is_none()))
        {
            // Nothing was named to focus and the keyboard is somewhere the user
            // is no longer looking. Handing it to the desktop is the only thing
            // that makes the model and the real foreground agree again.
            self.ask(self.platform.foreground_window());
            if let Err(e) = self.platform.focus_desktop() {
                tracing::debug!(error = %e, "could not take the keyboard off the old window");
            } else {
                self.foreground = None;
            }
            self.draw();
        }
        if let Some(rect) = changes.warp_mouse_to
            && self.core.mouse_follows_focus
            // The pointer stays with the keyboard, or focus follows mouse takes both.
            && !keyboard_stayed
            && !rect.is_empty()
        {
            let (x, y) = rect.center();
            if let Err(e) = self.platform.set_cursor_position(x, y) {
                tracing::debug!(error = %e, "could not warp the mouse");
            }
        }
    }

    /// Whether Mochi hid this window and the way it did so still holds. One
    /// that its program or the user brought back is on screen again.
    fn is_still_hidden(&self, hwnd: Hwnd) -> bool {
        match record(&self.hidden).behaviour_of(hwnd) {
            Some(HidingBehaviour::Minimize) => self.platform.is_minimized(hwnd),
            Some(HidingBehaviour::Cloak | HidingBehaviour::Hide) => {
                !self.platform.is_on_screen(hwnd)
            }
            None => false,
        }
    }

    /// Takes a window off screen the way the configuration asked for.
    fn hide_window(&mut self, hwnd: Hwnd) {
        let on_its_way = self.returning.remove(&hwnd);
        // Shown again, it is told again.
        if let Some(asked) = self.arrived_maximized.get_mut(&hwnd) {
            *asked = None;
        }
        // Off screen already: a second way would take the place of the first in
        // the record, and only the second would be undone. A restore that is
        // posted can still come, so that window is told again, the same way.
        let mut behaviour = self.core.window_hiding_behaviour;
        if self.is_still_hidden(hwnd) {
            match record(&self.hidden).behaviour_of(hwnd) {
                Some(first) if on_its_way && first != HidingBehaviour::Cloak => behaviour = first,
                _ => return,
            }
        }
        self.ask([hwnd]);
        // Read before the window is taken off screen. A hidden, cloaked or
        // minimized window is exactly the sort `window_info` fails on, and a
        // record that carries pid 0 and no class can never be matched against
        // the live window on the next start.
        let identity = self.platform.window_info(hwnd).ok();
        // A hidden window stays put when its screen goes, so a floating one is fetched from where it was.
        if let Some(info) = identity.as_ref()
            && !info.minimized
            && self.is_floating(window_id(hwnd))
            && self
                .core
                .monitors()
                .iter()
                .any(|m| m.size.intersects(&info.visible_frame()))
        {
            self.placed.borrow_mut().insert(hwnd, info.visible_frame());
        }
        // Written down before the call: a Mochi that dies in between leaves a
        // record of a window that is still on screen, which costs nothing. The
        // other way round it leaves a hidden window nobody knows of.
        let before = {
            let mut hidden = record(&self.hidden);
            let before = hidden.note_of(hwnd);
            if let Some(info) = identity {
                hidden.identify(hwnd, info.pid, &info.class);
            }
            hidden.hide(hwnd, behaviour);
            before
        };
        let mut result = match behaviour {
            HidingBehaviour::Cloak => self.platform.set_cloaked(hwnd, true),
            HidingBehaviour::Minimize => self.platform.show(hwnd, ShowState::Minimize),
            HidingBehaviour::Hide => self.platform.show(hwnd, ShowState::Hide),
        };
        // A few windows cannot be cloaked by anyone, tool windows and splash
        // screens among them, and any window goes uncloakable for a moment
        // while explorer restarts. Hiding is the closest thing, and the record
        // keeps the method actually used so the restore path undoes it.
        if matches!(behaviour, HidingBehaviour::Cloak) && result.is_err() {
            tracing::debug!(%hwnd, "window cannot be cloaked, hiding it instead");
            behaviour = HidingBehaviour::Hide;
            record(&self.hidden).hide(hwnd, behaviour);
            result = self.platform.show(hwnd, ShowState::Hide);
        }
        match result {
            Ok(()) => {
                if matches!(behaviour, HidingBehaviour::Minimize) {
                    self.minimize_unseen.insert(hwnd);
                }
                tracing::debug!(
                    %hwnd,
                    ?behaviour,
                    off_screen = record(&self.hidden).len(),
                    "took a window off screen and recorded it"
                );
            }
            Err(e) => {
                record(&self.hidden).put_back(hwnd, before);
                tracing::error!(%hwnd, ?behaviour, error = %e, "could not hide a window");
            }
        }
    }

    /// Takes off screen every managed window the model does not show and the
    /// hidden record does not already hold, or holds only until it is back.
    fn hide_what_the_model_hides(&mut self) {
        let visible: BTreeSet<WindowId> = self.core.visible_window_ids().into_iter().collect();
        let held: BTreeSet<Hwnd> = record(&self.hidden).handles().into_iter().collect();
        let mut owed = Changes::none();
        owed.hide = self
            .core
            .all_window_ids()
            .filter(|id| !visible.contains(id))
            .filter(|id| {
                let hwnd = handle(*id);
                !held.contains(&hwnd) || self.returning.contains(&hwnd)
            })
            .collect();
        // Through apply_changes, so a window that held the keyboard hands it on.
        self.apply_changes(owed);
    }

    /// Takes off screen again what somebody else brought back, on a workspace
    /// not in view. The record still holds it, so nothing else would. A cloak
    /// is not looked at: the taskbar and the programs cannot lift it.
    fn put_away_again(&mut self) {
        // A line of its own: the filters lock the record as well.
        let held = record(&self.hidden).handles();
        let mut owed = Changes::none();
        owed.hide = held
            .into_iter()
            .filter(|hwnd| self.core.is_managed(window_id(*hwnd)))
            .filter(|hwnd| self.is_put_away(*hwnd) && !self.is_still_hidden(*hwnd))
            .filter(|hwnd| record(&self.hidden).behaviour_of(*hwnd) != Some(HidingBehaviour::Cloak))
            .map(window_id)
            .collect();
        self.apply_changes(owed);
    }

    /// Takes off screen every scratchpad that does not hold the keyboard.
    fn hide_idle_scratchpads(&mut self) {
        let idle: Vec<Hwnd> = self
            .scratchpads
            .iter()
            .filter_map(|pad| pad.hwnd)
            .filter(|&hwnd| self.foreground != Some(hwnd))
            .filter(|&hwnd| {
                self.returning.contains(&hwnd)
                    || (!self.we_hid(hwnd) && self.platform.is_on_screen(hwnd))
            })
            .collect();
        for hwnd in idle {
            self.hide_window(hwnd);
        }
    }

    /// Brings a window back, undoing whatever took it off screen.
    fn show_window(&mut self, hwnd: Hwnd) {
        self.ask([hwnd]);
        // Read the record, do not take it. It is cleared further down, once
        // the window is actually back on screen.
        //
        // Clearing first and uncloaking after leaves a gap: the uncloak is a
        // cross-process call into the shell, so it takes tens of milliseconds
        // and longer while explorer is busy, and for that whole time the
        // window is off screen with nothing naming it. A `taskkill /f`, an End
        // task, or the power going out inside that gap strands it: cloaked,
        // out of the model, out of the record, and invisible to
        // `restore-windows`, which reads the record. Every workspace switch
        // comes through here, so the gap was opened dozens of times a day.
        // Uncloaking first costs at most one redundant uncloak on the next
        // start, which `recover` already tolerates.
        //
        // `record()`, not `lock().ok()`: this was the last reader that skipped
        // itself on a poisoned mutex, which would make it believe a window it
        // is holding was never hidden and leave it exactly where the ordering
        // above was about to.
        let previous = record(&self.hidden).behaviour_of(hwnd);
        let result = match previous {
            Some(behaviour) => crate::recover::undo_hiding(self.platform.as_ref(), hwnd, behaviour),
            // Not hidden by Mochi. Uncloak anyway when something else left it
            // cloaked, but never un-minimize a window the user minimized.
            None => match self.platform.window_info(hwnd) {
                Ok(info) if info.cloaked => self.platform.set_cloaked(hwnd, false),
                _ => Ok(()),
            },
        };
        match result {
            // Back on screen, so nothing is owed for it any more. This is the
            // only place the entry goes, and it goes after the fact.
            Ok(()) => {
                record(&self.hidden).show(hwnd);
                // Off screen while the displays changed, so it missed the
                // redraw the windows on screen were given. A beat later, so
                // the switch that brought it back has placed and focused it.
                if self.redraw_owed.remove(&hwnd) {
                    self.send_later(SLOW_APPLICATION_SETTLE, Event::Redraw(Redraw::Shown(hwnd)));
                }
            }
            // The entry was never removed, so a window that refused to come
            // back is still named by the record and the next attempt, the
            // restore hook and `restore-windows` all still know about it.
            Err(e) => {
                self.returning.insert(hwnd);
                tracing::error!(%hwnd, error = %e, "could not show a window");
            }
        }
        // Hidden in the middle of a redraw, it comes back from a minimize too.
        let from_a_minimize = matches!(
            previous,
            Some(HidingBehaviour::Minimize | HidingBehaviour::Hide)
        );
        if from_a_minimize || self.coming_back.contains_key(&hwnd) {
            self.note_return(hwnd, false);
        }
    }

    /// Gives a window the foreground, unless it already has it.
    /// Whether a change set that named no window to focus has stranded the
    /// keyboard on a window the user has navigated away from.
    ///
    /// Three ways that happens, and the model reports none as a focus change
    /// because from its point of view there is simply nothing to focus:
    ///
    /// - the focused monitor moved to a workspace with no window on it, so the
    ///   keyboard stays on the screen the user just left, every border goes
    ///   unfocused, and the next thing typed lands on the other screen;
    /// - the window holding the keyboard was just taken off screen, which is
    ///   every switch to an empty workspace. Windows then hands the foreground
    ///   to whatever it likes, which can be a window on another monitor.
    /// - the window holding the keyboard was sent to another screen and the
    ///   workspace it left has nothing else to focus.
    fn keyboard_was_left_behind(&self, changes: &Changes) -> bool {
        // The window holding the keyboard has just been taken off screen by
        // this very change set. Whatever else is true, it cannot keep it.
        if self.foreground.is_some_and(|held| {
            changes
                .hide
                .iter()
                .chain(&changes.sent_away)
                .any(|id| handle(*id) == held)
        }) {
            return true;
        }
        if !changes.focused_monitor_changed {
            return false;
        }
        // The model moved to another monitor and named no window to focus
        // there. That strands the keyboard only when it is on a window Mochi
        // put somewhere the user is no longer looking -- which means a window
        // Mochi manages. A window it does not manage was never moved by it, is
        // still on screen, and is where the user deliberately put the focus;
        // taking the keyboard off that and handing it to the desktop undoes
        // the user's own choice and gives them nothing back.
        self.foreground
            .is_none_or(|held| self.core.is_managed(window_id(held)))
    }

    /// The window in front, when it is one Mochi leaves out of the layout: a
    /// dialog, an ignored or elevated program, a shown scratchpad.
    ///
    /// Asked of Windows rather than read from `foreground`, which can be old.
    /// A window that is merely not managed yet does not count, nor does the
    /// shell: with the desktop in front nobody holds the keyboard.
    fn untiled_in_front(&self) -> Option<Hwnd> {
        let front = self.platform.foreground_window()?;
        if self.core.is_managed(window_id(front)) {
            return None;
        }
        let info = self.platform.window_info(front).ok()?;
        let on_screen = info.visible && !info.minimized && !info.cloaked;
        // An overlay nobody can type into has no keyboard to keep.
        let takes_keys = !matches!(
            is_manageable_with(&info, false),
            Err(Unmanageable::NoActivate | Unmanageable::ClickThrough)
        );
        let left_out = self.scratchpad_holding(front).is_some()
            || !self.is_candidate(&info)
            || self.rules_say_ignore(&info);
        (on_screen && takes_keys && left_out && !is_shell(&info)).then_some(front)
    }

    /// Gives a window the keyboard, unless nobody asked for it and the window
    /// in front is one Mochi must not take it from.
    ///
    /// Returns false when the move was left out for that reason.
    fn focus_hwnd(&mut self, hwnd: Hwnd) -> bool {
        // `foreground` is what the last event said, and a dialog can be in
        // front whose event is still in the queue.
        if self.foreground == Some(hwnd)
            && (self.asked_by_user || self.untiled_in_front().is_none())
        {
            return true;
        }
        if !self.asked_by_user
            && let Some(front) = self.fullscreen_in_front()
            && front != hwnd
        {
            tracing::debug!(%hwnd, %front, "a fullscreen window is in front, the focus stays with it");
            return false;
        }
        if !self.asked_by_user
            && let Some(front) = self.untiled_in_front()
            && front != hwnd
        {
            tracing::debug!(%hwnd, %front, "a window outside the layout is in front, the focus stays with it");
            return false;
        }
        // Focusing a minimized window raises it. When everything is minimized
        // at once, the next in line is down too.
        if !self.asked_by_user
            && !self.we_hid(hwnd)
            && !self.coming_back.contains_key(&hwnd)
            && self.platform.is_minimized(hwnd)
        {
            tracing::debug!(%hwnd, "minimized, the focus does not bring it back");
            return false;
        }
        // Both, because the keyboard is taken from one and given to the other.
        let front = self.platform.foreground_window();
        self.ask(front.into_iter().chain([hwnd]));
        match self.platform.focus(hwnd) {
            Ok(()) => self.foreground = Some(hwnd),
            Err(e) => tracing::debug!(%hwnd, error = %e, "could not focus"),
        }
        true
    }

    /// Moves every window of one workspace onto its tile.
    fn apply_workspace(&mut self, monitor: usize, workspace: usize) {
        let placements = self.placements_for(monitor, workspace);
        if !placements.is_empty() {
            tracing::debug!(monitor, workspace, windows = placements.len(), "retiling");
            self.ask(placements.iter().map(|&(hwnd, _)| hwnd));
            self.apply_layout(&placements);
        }
        // The visuals are not drawn here. They belong to the whole desktop at
        // once and are done in `apply_changes`, after every workspace of the
        // change set has been placed. A workspace with nothing to tile still
        // gets its pass that way: a workspace holding only floating windows
        // wants a border on the focused one, and an emptied workspace has to
        // drop the borders it had.
    }

    /// Every visible window of the desktop, classified for the borders and
    /// transparency pass: which one has the focus, the [`mochi_render::BorderKind`]
    /// it should draw with, and the rest as the transparency set.
    ///
    /// Every monitor at once, deliberately. The border manager is handed the
    /// complete desired set and removes every border it was not shown, and a
    /// change set carries one `retiled` entry per monitor, so a set built from
    /// a single monitor has the screens taking each other's borders away on
    /// every pass.
    fn visuals_targets(&self) -> crate::visuals::VisualsTargets {
        let mut targets = crate::visuals::VisualsTargets::default();
        let focused_monitor = self.core.focused_indices().ok().map(|(monitor, _)| monitor);
        for monitor in 0..self.core.monitors().len() {
            let workspace = self
                .core
                .monitors()
                .get(monitor)
                .map_or(0, Monitor::focused_workspace_idx);
            self.push_visuals_targets(
                monitor,
                workspace,
                focused_monitor == Some(monitor),
                &mut targets,
            );
        }
        self.push_scratchpad_targets(&mut targets);
        targets
    }

    /// The part of [`WindowManager::visuals_targets`] that belongs to one
    /// workspace. Adds nothing when the workspace is not the one showing on
    /// its monitor, matching [`WindowManager::placements_for`], and nothing for
    /// a maximized workspace, which is Windows' business rather than the
    /// layout's.
    ///
    /// `has_focus` is true only for the monitor the desktop focus is on: one
    /// window on the whole desktop carries the focused border, and every other
    /// screen draws unfocused ones.
    fn push_visuals_targets(
        &self,
        monitor: usize,
        workspace: usize,
        has_focus: bool,
        targets: &mut crate::visuals::VisualsTargets,
    ) {
        use mochi_render::BorderKind;

        let Some(display) = self.core.monitors().get(monitor) else {
            return;
        };
        if display.focused_workspace_idx() != workspace {
            return;
        }
        let Ok(target) = self.core.workspace(monitor, workspace) else {
            return;
        };
        if target.is_maximized() {
            return;
        }
        // The same as a maximized workspace: the screen belongs to the window,
        // so no border is drawn over the game and nothing on it is faded.
        if self.is_frozen(monitor) {
            return;
        }

        let focused = if has_focus {
            target.focused_window_id().map(handle)
        } else {
            None
        };
        if has_focus {
            targets.focused = focused;
        }
        let focused_kind = if target.is_monocle() {
            BorderKind::Monocle
        } else if target.focus_is_floating() {
            BorderKind::Floating
        } else if target
            .focused_container()
            .is_some_and(mochi_core::model::Container::is_stack)
        {
            BorderKind::Stack
        } else {
            BorderKind::Single
        };

        let platform = self.platform.as_ref();
        let rules = &self.core.rules;
        let fullscreen = &self.fullscreen;
        let mut push = |hwnd: Hwnd, rect: Rect| {
            if fullscreen.contains_key(&hwnd) {
                return;
            }
            let kind = if Some(hwnd) == focused {
                focused_kind
            } else {
                BorderKind::Unfocused
            };
            // A window that cannot be layered safely, or that a transparency
            // ignore rule names, keeps its borders but is never faded.
            if kind == BorderKind::Unfocused
                && !platform
                    .window_info(hwnd)
                    .is_ok_and(|info| stays_opaque(rules, &info))
            {
                targets.unfocused.push(hwnd);
            }
            targets.tiled.push((hwnd, rect, kind));
        };

        if let Some(container) = target.monocle_container() {
            if let Some(id) = container.focused_window_id()
                && let Some(work_area) = self.core.work_area_for(monitor, workspace)
            {
                // Scaled, like every other tile, and it has to be spelled
                // out because getting it wrong was invisible on one monitor:
                // at a scale of 1.0 a monocle came out ten physical pixels
                // larger per side than the tile it replaced on a 150% screen,
                // and the border followed the same wrong rectangle, while on a
                // 96 DPI screen the two agreed exactly.
                let rect = target.full_rect_scaled(
                    work_area,
                    self.core.default_workspace_padding,
                    self.core.default_container_padding,
                    self.core.padding_scale(monitor),
                );
                push(handle(id), rect);
            }
        } else {
            for (container, rect) in target.containers().iter().zip(target.latest_layout()) {
                if let Some(id) = container.focused_window_id() {
                    push(handle(id), *rect);
                }
            }
            for window in target.floating_windows().iter() {
                let floating_hwnd = handle(window.id);
                if let Ok(info) = self.platform.window_info(floating_hwnd) {
                    // The window rect includes the invisible resize border, so
                    // a border drawn around it sits several pixels outside the
                    // frame the user actually sees.
                    push(floating_hwnd, info.visible_frame());
                }
            }
        }
    }

    /// The rectangle every visible window of a workspace should occupy.
    ///
    /// A workspace nobody is looking at gets nothing: its windows are off
    /// screen, and moving a cloaked window only makes it flicker when it comes
    /// back. Floating windows are left exactly where the user put them.
    ///
    /// A monitor a fullscreen window holds gets nothing either, and neither
    /// does a fullscreen window anywhere else: pulling one back into its tile
    /// ends the game's fullscreen or cuts the video down to a tile.
    fn placements_for(&self, monitor: usize, workspace: usize) -> Vec<(Hwnd, Rect)> {
        if self.is_frozen(monitor) {
            return Vec::new();
        }
        let mut placements = self.layout_for(monitor, workspace);
        placements.retain(|(hwnd, _)| !self.fullscreen.contains_key(hwnd));
        placements
    }

    /// Where the layout puts every visible window of a workspace, fullscreen
    /// windows or not. [`WindowManager::placements_for`] is what is applied.
    fn layout_for(&self, monitor: usize, workspace: usize) -> Vec<(Hwnd, Rect)> {
        let Some(display) = self.core.monitors().get(monitor) else {
            return Vec::new();
        };
        if display.focused_workspace_idx() != workspace {
            return Vec::new();
        }
        let Ok(target) = self.core.workspace(monitor, workspace) else {
            return Vec::new();
        };
        // A maximized window is Windows' business, not the layout's.
        if target.is_maximized() {
            return Vec::new();
        }
        let Some(work_area) = self.core.work_area_for(monitor, workspace) else {
            return Vec::new();
        };

        if let Some(container) = target.monocle_container() {
            let rect = target.full_rect_scaled(
                work_area,
                self.core.default_workspace_padding,
                self.core.default_container_padding,
                self.core.padding_scale(monitor),
            );
            return container
                .focused_window_id()
                .map(|id| (handle(id), rect))
                .into_iter()
                .collect();
        }

        target
            .containers()
            .iter()
            .zip(target.latest_layout())
            .filter_map(|(container, rect)| {
                container.focused_window_id().map(|id| (handle(id), *rect))
            })
            .collect()
    }

    // -----------------------------------------------------------------
    // event handling
    // -----------------------------------------------------------------

    fn on_event(&mut self, event: Event) -> Flow {
        self.drop_unreachable_windows();
        self.drop_marked_windows();
        // Never on the flood paths. A window does not stop being on screen
        // because it moved or because its title changed, and a drag delivers
        // `LocationChange` hundreds of times a second. Measured on this
        // machine: asking costs about 200 microseconds per event with ten
        // windows on screen, because the cloak state is a cross-process call
        // into DWM at roughly 15 microseconds a window. Spending a tenth of a
        // core during every drag to re-ask a question whose answer cannot have
        // changed is how a window manager stops feeling smooth.
        // `Platform::is_maximized` is a separate call for exactly this reason.
        if !matches!(
            event,
            Event::Window {
                kind: WindowEventKind::LocationChange | WindowEventKind::NameChange,
                ..
            }
        ) {
            self.drop_vanished_windows();
        }
        match event {
            Event::Window { kind, hwnd } => {
                self.on_window_event(kind, hwnd);
                Flow::Continue
            }
            Event::Monitors(kind) => {
                self.on_monitor_event(kind);
                Flow::Continue
            }
            Event::Session(kind) => {
                tracing::info!(?kind, "session change");
                self.notify(NotificationEvent::SessionChange { kind });
                Flow::Continue
            }
            Event::MouseFocus { hwnd } => {
                self.on_mouse_focus(hwnd);
                Flow::Continue
            }
            Event::ConfigChanged(path) => {
                if self.is_the_hotkey_file(&path) {
                    tracing::info!(path = %path.display(), "the hotkey file changed on disk");
                    self.reload_hotkeys();
                } else {
                    tracing::info!(path = %path.display(), "the configuration changed on disk");
                    // Already logged by the loader; a file saved half way
                    // through an edit is an everyday event here.
                    let _ = self.reload_config();
                }
                Flow::Continue
            }
            Event::Hotkey { trigger, action } => self.on_hotkey(trigger, *action),
            Event::Command { command, reply } => {
                let name = command.name();
                let (response, flow) = self.handle_command(*command);
                tracing::debug!(command = name, ok = response.is_ok(), "command handled");
                reply.send(response);
                flow
            }
            Event::RetileMonitor(id) => {
                self.retile_monitor(id);
                Flow::Continue
            }
            Event::Redraw(step) => {
                self.on_redraw(step);
                Flow::Continue
            }
            Event::MinSizeCheck(hwnd) => {
                self.recheck_min_size(hwnd);
                Flow::Continue
            }
            // What it is about was looked at above, as before every event. A
            // program that has not worked off its calls is given more time.
            Event::ReturnCheck(hwnd) => {
                let waits = self.coming_back.contains_key(&hwnd)
                    || self.arrived_maximized.contains_key(&hwnd);
                if waits && self.platform.is_behind(hwnd) {
                    self.send_later(DISPLAY_SETTLE, Event::ReturnCheck(hwnd));
                }
                Flow::Continue
            }
            Event::SessionEndCancelled => {
                // The restore for the session end emptied the record; paused, the resume does this.
                // It kept the programs that did not answer: their show is still on its way.
                let owed = std::mem::take(&mut record(&self.hidden).owed);
                self.returning.extend(owed);
                self.scratchpads_owed = self.core.is_paused;
                if !self.core.is_paused {
                    // It cleared every fade behind the visuals' back; the retile sets them again.
                    self.clear_visuals();
                    self.hide_idle_scratchpads();
                    self.hide_what_the_model_hides();
                    self.retile();
                }
                Flow::Continue
            }
            Event::Shutdown(reason) => {
                tracing::info!(?reason, "shutting down");
                Flow::Stop
            }
        }
    }

    /// Runs what a bound key press asked for.
    ///
    /// The press never reached the desktop, so a command that fails has to say
    /// so in the log: there is no shell to print an error to and no window that
    /// saw the key.
    fn on_hotkey(&mut self, trigger: mochi_hotkey::Trigger, action: mochi_hotkey::Action) -> Flow {
        match action {
            mochi_hotkey::Action::Command(command) => {
                let name = command.name();
                let (response, flow) = self.handle_command(command);
                match response.error_message() {
                    Some(message) => {
                        tracing::warn!(%trigger, command = name, message, "hotkey was refused");
                    }
                    None => tracing::info!(%trigger, command = name, "hotkey"),
                }
                flow
            }
            mochi_hotkey::Action::Shell { shell, line } => {
                crate::events::hotkey::run_shell(shell, &line);
                Flow::Continue
            }
            // The hook thread owns the active mode and switched it on the
            // press; this is the record of it in the log.
            mochi_hotkey::Action::Mode(mode) => {
                tracing::info!(%trigger, mode, "hotkey mode");
                Flow::Continue
            }
        }
    }

    /// Where window events become tree updates.
    fn on_window_event(&mut self, kind: WindowEventKind, hwnd: Hwnd) {
        match kind {
            WindowEventKind::LocationChange => {
                // The sweep leaves this event out, and it can be the first to
                // find the window back.
                if self.coming_back.contains_key(&hwnd) {
                    self.follow_returns();
                }
                if self.arrived_maximized.contains_key(&hwnd) {
                    self.follow_arrivals();
                }
                self.note_game_in_a_pause(hwnd);
                self.follow_external_maximize(hwnd);
                self.fetch_from_nowhere(hwnd);
                self.follow_floating_move(hwnd);
                self.notice_refused_tile(hwnd);
            }
            WindowEventKind::Destroyed => {
                self.scratchpad_window_closed(hwnd);
                if self.lives_in_the_tray(hwnd) {
                    // The application put its window away rather than closing:
                    // the handle is still a live window and the same one comes
                    // back when the user opens it from the tray. It leaves the
                    // layout like any other window that went off screen, but it
                    // keeps its place in the ledgers, because what comes back
                    // is the window that left and not a new one.
                    self.unmanage(hwnd, "a tray application put its window away");
                } else {
                    self.unmanage(hwnd, "destroyed");
                    // A window that is really gone leaves every record, also those `unmanage` keeps or misses.
                    if self.platform.window_info(hwnd).is_err() {
                        record(&self.hidden).show(hwnd);
                        self.returning.remove(&hwnd);
                        for lost in &mut self.lost {
                            for workspace in lost.screen.workspaces_mut().iter_mut() {
                                workspace.remove_window(window_id(hwnd));
                            }
                        }
                    }
                    // The handle is free now and Windows will hand it to another
                    // window, which has to be routed by the initial rules on its
                    // own account.
                    self.routed.remove(&hwnd);
                    self.minimized.remove(&hwnd);
                    self.appeared.remove(&hwnd);
                    self.floats_for_life.remove(&hwnd);
                    self.floats_owed.remove(&hwnd);
                    self.homeward.remove(&hwnd);
                    self.core.forget_choice(window_id(hwnd));
                    self.unmanaged_by_user.remove(&hwnd);
                    self.redraw_owed.remove(&hwnd);
                    self.placed.borrow_mut().remove(&hwnd);
                    self.fetched.borrow_mut().remove(&hwnd);
                    self.min_size_checks.remove(&hwnd);
                    self.min_size_changes.remove(&hwnd);
                }
            }
            WindowEventKind::Hidden | WindowEventKind::Cloaked => {
                // Mochi's own cloak comes back as an event; ignoring it is what
                // keeps a workspace switch from unmanaging everything it hid.
                let ours = self.we_hid(hwnd);
                tracing::debug!(
                    %hwnd,
                    kind = kind.as_str(),
                    ours,
                    off_screen = record(&self.hidden).len(),
                    managed = self.core.is_managed(window_id(hwnd)),
                    "a window went off screen"
                );
                // One that arrives after the window is back on screen is the
                // late echo of a switch already undone (ws1, ws2, ws1 in quick
                // succession): the record is gone, but the window is showing.
                if !ours && !self.platform.is_on_screen(hwnd) {
                    self.unmanage(hwnd, kind.as_str());
                }
            }
            WindowEventKind::Created | WindowEventKind::Shown | WindowEventKind::Uncloaked => {
                // Only these say that a window is new. One Mochi left alone
                // before the pause can move or be restored in it as well.
                if self.core.is_paused
                    && kind != WindowEventKind::Uncloaked
                    && !self.core.is_managed(window_id(hwnd))
                {
                    self.appeared
                        .entry(hwnd)
                        .or_insert_with(std::time::Instant::now);
                }
                self.window_appeared(hwnd);
                // The screens can have changed while it was hidden.
                self.settle_tile(hwnd);
            }
            WindowEventKind::MinimizeStart => {
                // Mochi's own minimize comes back as an event, exactly the way
                // its own cloak does. Acting on it would unmanage every window
                // the workspace switch had just hidden, and `unmanage` clears
                // the hidden record as it goes, so nothing would be left that
                // knows those windows are off screen and owed back.
                let expected = self.minimize_unseen.remove(&hwnd);
                // Already on its way back, with Mochi's own minimize reported:
                // this one is the user's.
                let while_returning = !expected
                    && self.coming_back.contains_key(&hwnd)
                    && !self.is_put_away(hwnd)
                    && self.platform.is_minimized(hwnd);
                if while_returning && self.core.is_managed(window_id(hwnd)) {
                    record(&self.hidden).show(hwnd);
                    self.returning.remove(&hwnd);
                    self.let_go_minimized(hwnd, "minimized on its way back");
                    return;
                }
                let ours = self.we_hid(hwnd);
                tracing::debug!(
                    %hwnd,
                    ours,
                    already_minimized = self.minimized.contains(&hwnd),
                    off_screen = record(&self.hidden).len(),
                    managed = self.core.is_managed(window_id(hwnd)),
                    "a window reported itself minimized"
                );
                if ours || expected || self.minimized.contains(&hwnd) {
                    tracing::debug!(%hwnd, "our own minimize, leaving the window managed");
                } else if self.core.is_managed(window_id(hwnd)) {
                    self.minimized.insert(hwnd);
                    self.unmanage(hwnd, "minimized");
                }
            }
            WindowEventKind::MinimizeEnd => {
                self.minimize_unseen.remove(&hwnd);
                self.window_restored(hwnd);
            }
            WindowEventKind::Foreground => self.window_focused(hwnd),
            WindowEventKind::MoveSizeStart => {
                self.drag_start = self.platform.visible_frame(hwnd).map(|frame| (hwnd, frame));
            }
            WindowEventKind::MoveSizeEnd => self.window_dropped(hwnd),
            WindowEventKind::NameChange => self.window_renamed(hwnd),
        }
    }

    /// Keeps the model honest when the USER maximizes or restores a window.
    ///
    /// Windows has no event of its own for this; pressing the maximize button
    /// arrives as an ordinary location change. Nothing read it, and
    /// `WindowInfo::maximized` had no reader anywhere in the daemon, so the
    /// model went on calling the window normally tiled while Windows had it
    /// zoomed. A zoomed window ignores every rectangle `SetWindowPos` gives it,
    /// so the window simply sat at full screen, refusing its tile, with nothing
    /// logged and no command able to explain it.
    ///
    /// Adopted rather than undone: the user asked for the window to be big, and
    /// Mochi has its own maximize that means exactly that. Undoing it would
    /// mean a maximize button that visibly fights back.
    ///
    /// No ledger is needed to tell Mochi's own maximize from the user's, unlike
    /// the cloak and minimize paths. The model is updated BEFORE the call that
    /// maximizes the window is issued, so by the time the location change
    /// arrives the model and Windows already agree, and agreeing is exactly
    /// what this returns early on. A ledger was written first and it was worse
    /// than redundant: it also suppressed the RESTORE direction.
    fn follow_external_maximize(&mut self, hwnd: Hwnd) {
        let id = window_id(hwnd);
        // The cheap check first. This runs on the flood path: a window being
        // dragged emits hundreds of these a second.
        if !self.core.is_managed(id) {
            return;
        }
        // Before the maximize: a fullscreen window is neither tiled nor
        // maximized, and some games report themselves zoomed as well.
        if self.follow_fullscreen(hwnd) || self.is_arriving(hwnd) {
            return;
        }
        let Some((monitor, workspace)) = self.core.locate_window(id) else {
            return;
        };
        let Ok(target) = self.core.workspace(monitor, workspace) else {
            return;
        };
        // Monocle owns the screen already; a maximize underneath it is not
        // something the model can hold, and `toggle_maximize` refuses anyway.
        if target.is_monocle() {
            return;
        }

        // Still in the hand of the user: Windows maximizes a window dragged to
        // the top of a screen, and which screen that is the drop says.
        if self.drag_start.is_some_and(|(held, _)| held == hwnd) && self.is_floating(id) {
            return;
        }

        // Down by Mochi's own minimize, for a redraw: a minimized window reads as not maximized.
        if self.minimized.contains(&hwnd) {
            return;
        }
        let model_says = target.maximized_window().map(|w| w.id) == Some(id);
        let windows_says = self.platform.is_maximized(hwnd);
        if model_says == windows_says {
            return;
        }
        // Only the window the model is actually pointing at can be toggled, and
        // maximizing a window is a click on it, so it is the focused one.
        if self.core.focused_window_id() != Some(id) {
            return;
        }

        match self.core.toggle_maximize() {
            Ok(mut changes) => {
                tracing::info!(
                    %hwnd,
                    maximized = windows_says,
                    "following a maximize the user made"
                );
                if windows_says {
                    // It is already maximized on screen. Telling Windows to do
                    // it again is at best wasted and at worst a second round of
                    // events to read.
                    changes.maximize = None;
                } else {
                    // Likewise: the user already restored it.
                    changes.restore.retain(|other| *other != id);
                }
                self.apply_changes(changes);
            }
            Err(e) => tracing::debug!(%hwnd, error = %e, "could not follow the maximize"),
        }
    }

    /// Takes the border along when a floating window or a scratchpad moves.
    ///
    /// A tile's border is drawn on the tile, and only a layout moves that.
    /// A floating window or a scratchpad gets its border from its own frame,
    /// read when the borders are drawn, and nothing drew them again when such
    /// a window moved: dropping a floating window returns before any layout,
    /// and an application moving its own window raises nothing but location
    /// changes. The border stayed where the window had been.
    ///
    /// On the flood path, so the model is asked first, and only a window that
    /// floats on a workspace being shown is read from the desktop.
    fn follow_floating_move(&mut self, hwnd: Hwnd) {
        if self.core.is_paused {
            return;
        }
        let id = window_id(hwnd);
        let floats_on_screen = self.scratchpad_holding(hwnd).is_some()
            || self
                .core
                .locate_window(id)
                .is_some_and(|(monitor, workspace)| {
                    self.core
                        .monitors()
                        .get(monitor)
                        .is_some_and(|display| display.focused_workspace_idx() == workspace)
                        && self.core.workspace(monitor, workspace).is_ok_and(|target| {
                            target.floating_windows().position(|w| w.id == id).is_some()
                        })
                });
        if !floats_on_screen || self.we_hid(hwnd) {
            return;
        }
        if let Ok(info) = self.platform.window_info(hwnd) {
            // A fullscreen window has no border to take along.
            if !self.fullscreen.contains_key(&hwnd) {
                self.visuals.follow_window(hwnd, info.visible_frame());
            }
            let dragged = self.drag_start.is_some_and(|(held, _)| held == hwnd);
            if !dragged && !self.visuals.is_moving(hwnd) {
                self.refile_floating(&info);
            }
        }
    }

    /// Files a floating window under the screen it is on, in the workspace in
    /// view there.
    ///
    /// Without this a window dragged to another screen left it when the
    /// workspace of its first screen was switched. The window itself is not
    /// touched, so no layout runs for it.
    fn refile_floating(&mut self, info: &WindowInfo) {
        let (hwnd, id) = (info.hwnd, window_id(info.hwnd));
        if self.core.is_paused
            || info.minimized
            || self.we_hid(hwnd)
            || self.scratchpad_holding(hwnd).is_some()
        {
            return;
        }
        let Some(screen) = info
            .monitor
            .and_then(|at| self.core.monitor_idx_for_id(at.0))
        else {
            return;
        };
        let before = self.focus();
        let holds_keyboard = self.platform.foreground_window() == Some(hwnd);
        match self.core.refile_floating(id, screen, holds_keyboard) {
            Ok(true) => {
                tracing::debug!(%hwnd, screen, "a floating window went to another screen");
                self.draw_visuals();
                self.announce(before);
            }
            Ok(false) => {}
            Err(e) => tracing::debug!(%hwnd, error = %e, "could not refile a floating window"),
        }
    }

    /// Files every floating window on screen under the screen it is on now:
    /// what the user moved during a pause was not followed.
    fn refile_after_pause(&mut self) {
        self.fetch_all_from_nowhere();
        for hwnd in self.core.visible_window_ids().into_iter().map(handle) {
            if let Ok(info) = self.platform.window_info(hwnd) {
                self.refile_floating(&info);
            }
        }
    }

    /// Brings a window back that lies on no screen, where Mochi once sent it.
    /// One anywhere else off screen was put there by its program.
    fn fetch_from_nowhere(&self, hwnd: Hwnd) {
        // Nothing is moved in a pause, so no way home is written down either.
        if self.core.is_paused {
            return;
        }
        let Some(sent) = self.placed.borrow().get(&hwnd).copied() else {
            return;
        };
        let screens = self.core.monitors();
        if screens.iter().any(|m| m.size.intersects(&sent)) {
            return;
        }
        // One that was let go of in the meantime belongs to no screen.
        let at = self.core.locate_window(window_id(hwnd));
        let Some(area) = at
            .or_else(|| self.core.focused_indices().ok())
            .and_then(|(monitor, _)| screens.get(monitor))
            .map(|m| m.work_area)
        else {
            return;
        };
        let lies_there = self.platform.window_info(hwnd).is_ok_and(|info| {
            let frame = info.visible_frame();
            !info.minimized && (frame.left, frame.top) == (sent.left, sent.top)
        });
        if lies_there {
            tracing::info!(%hwnd, "a window went to a screen that is gone, bringing it back");
            let width = sent.width().min(area.width());
            let height = sent.height().min(area.height());
            let left = area.left + (area.width() - width) / 2;
            let top = area.top + (area.height() - height) / 2;
            let to = Rect::new(left, top, left + width, top + height);
            if self.is_floating(window_id(hwnd)) {
                // Fetched twice, it still belongs where it lay first.
                let mut fetched = self.fetched.borrow_mut();
                let from = fetched
                    .get(&hwnd)
                    .filter(|(_, put)| (put.left, put.top) == (sent.left, sent.top))
                    .map_or(sent, |(from, _)| *from);
                fetched.insert(hwnd, (from, to));
            }
            self.apply_layout(&[(hwnd, to)]);
        }
    }

    /// Sends a fetched window back once its old place is on a screen again, as
    /// after sleep or a game. One that was moved in the meantime stays.
    fn return_the_fetched(&self) {
        // Nothing is moved in a pause, and its end asks again.
        if self.core.is_paused {
            return;
        }
        let screens = self.core.monitors();
        let back: Vec<(Hwnd, (Rect, Rect))> = self
            .fetched
            .borrow()
            .iter()
            .filter(|(_, (from, _))| screens.iter().any(|m| m.size.intersects(from)))
            .map(|(hwnd, way)| (*hwnd, *way))
            .collect();
        for (hwnd, (from, put)) in back {
            self.fetched.borrow_mut().remove(&hwnd);
            let lies_there = self.platform.window_info(hwnd).is_ok_and(|info| {
                let frame = info.visible_frame();
                !info.minimized && (frame.left, frame.top) == (put.left, put.top)
            });
            if lies_there && self.is_floating(window_id(hwnd)) {
                tracing::info!(%hwnd, "a screen is back, and so is a window on it");
                self.apply_layout(&[(hwnd, from)]);
            }
        }
    }

    fn fetch_all_from_nowhere(&self) {
        self.return_the_fetched();
        // A line of its own: bringing one back writes to the map.
        let placed: Vec<Hwnd> = self.placed.borrow().keys().copied().collect();
        for hwnd in placed {
            self.fetch_from_nowhere(hwnd);
        }
    }

    /// The tile a window is shown in right now, if it is shown in one.
    ///
    /// Only a window the layout places: the shown window of a tiled container
    /// on a workspace someone is looking at. A floating, maximized, monocled
    /// or fullscreen window, one buried in a stack and one Mochi has hidden
    /// all have no tile to be measured against.
    fn shown_tile(&self, hwnd: Hwnd) -> Option<Rect> {
        let id = window_id(hwnd);
        let (monitor, workspace) = self.core.locate_window(id)?;
        if self.core.monitors().get(monitor)?.focused_workspace_idx() != workspace
            || self.fullscreen.contains_key(&hwnd)
        {
            return None;
        }
        let target = self.core.workspace(monitor, workspace).ok()?;
        if target.is_monocle() || target.is_maximized() {
            return None;
        }
        let idx = target.container_idx_for_window(id)?;
        if target.containers().get(idx)?.focused_window_id() != Some(id) {
            return None;
        }
        target.latest_layout().get(idx).copied()
    }

    /// Notices a tiled window that came out bigger than its tile.
    ///
    /// Almost always that is a window refusing to shrink below a minimum size
    /// Mochi did not know about: it was asked before the application had set
    /// one, it did not answer in time, or the application raised it since.
    /// Asking again on the spot would be asking in the middle of whatever is
    /// moving the window, and on the flood path; an animation shrinking a
    /// window into its tile passes through every size bigger than the tile.
    /// So this only takes note, once per window, and the question is asked
    /// when the window has had time to settle.
    fn notice_refused_tile(&mut self, hwnd: Hwnd) {
        // The cheap checks first: this runs for every location change.
        if self.core.is_paused
            || self.min_size_checks.contains(&hwnd)
            || !self.core.is_managed(window_id(hwnd))
        {
            return;
        }
        if !self.bigger_than_its_tile(hwnd) {
            return;
        }
        self.min_size_checks.insert(hwnd);
        self.send_later(MIN_SIZE_SETTLE, Event::MinSizeCheck(hwnd));
    }

    /// `true` when a shown, tiled window covers more than its tile.
    fn bigger_than_its_tile(&self, hwnd: Hwnd) -> bool {
        let Some(tile) = self.shown_tile(hwnd) else {
            return false;
        };
        let Some(frame) = self.platform.visible_frame(hwnd) else {
            return false;
        };
        frame.width() > tile.width() + MIN_SIZE_SLACK
            || frame.height() > tile.height() + MIN_SIZE_SLACK
    }

    /// Asks a window that settled bigger than its tile how small it can go,
    /// and lays its workspace out around the answer.
    ///
    /// Nothing happens when the window has fitted itself in the meantime, or
    /// when its answer is the one Mochi already had: the layout has given it
    /// all the room the answer asks for, and asking the layout again would
    /// change nothing. That is also what stops this from ever looping on a
    /// window that is bigger than what it says it needs.
    fn recheck_min_size(&mut self, hwnd: Hwnd) {
        self.min_size_checks.remove(&hwnd);
        if self.core.is_paused || !self.bigger_than_its_tile(hwnd) {
            return;
        }
        // A window that is bigger than its tile has a minimum, so no answer
        // here is a window too busy to give one, never one whose minimum went
        // away. Forgetting what it said before would shrink its tile below
        // what it accepts, and the next check would only put it back.
        let Some(min_size) = self.platform.min_size(hwnd) else {
            tracing::debug!(%hwnd, "a window bigger than its tile did not say how small it can go");
            return;
        };
        let id = window_id(hwnd);
        if self.core.window(id).and_then(|w| w.min_size) == Some(min_size) {
            tracing::debug!(
                %hwnd,
                ?min_size,
                "a window is bigger than its tile and its minimum size has not changed"
            );
            return;
        }
        let now = std::time::Instant::now();
        let (count, since) = self.min_size_changes.entry(hwnd).or_insert((0, now));
        if now.duration_since(*since) > MIN_SIZE_CHANGE_WINDOW {
            (*count, *since) = (0, now);
        }
        if *count >= MIN_SIZE_CHANGES {
            tracing::debug!(%hwnd, ?min_size, "a window keeps changing its minimum size, leaving it be");
            return;
        }
        *count += 1;
        let changes = self.core.set_window_min_size(id, Some(min_size));
        tracing::info!(
            %hwnd,
            ?min_size,
            "a window is bigger than its tile, laying it out around its minimum size"
        );
        self.apply_changes(changes);
    }

    /// Asks every window on screen how small it can go, for a retile.
    ///
    /// The only other time a window is asked again is when it turns out bigger
    /// than its tile, which never notices a minimum the application lowered.
    /// A retile is Mochi being asked to look again, so it asks. A window that
    /// does not answer keeps what it said before.
    fn refresh_min_sizes(&mut self) {
        if self.core.is_paused {
            return;
        }
        for id in self.core.visible_window_ids() {
            if let Some(min_size) = self.platform.min_size(handle(id)) {
                // The retile right after this lays everything out.
                let _ = self.core.set_window_min_size(id, Some(min_size));
            }
        }
    }

    /// The monitor a managed window has taken over, if it has.
    ///
    /// On the location-change path, which is the flood path, so the cheap
    /// questions come first. Nearly every window has a title bar, and for
    /// those this is one style read and one rect read. A window without one
    /// that covers no monitor, which is every frameless application in a
    /// tile, costs a comparison per monitor on top. Only a window that really
    /// covers a monitor is looked up in the model and the rules.
    fn fullscreen_monitor(&self, hwnd: Hwnd) -> Option<usize> {
        if !self.core.fullscreen_passthrough {
            return None;
        }
        let shape = self.platform.window_shape(hwnd)?;
        let id = window_id(hwnd);
        // Over several screens at once it stays with the one it belongs to.
        let own = self.core.locate_window(id).map(|(monitor, _)| monitor);
        let (monitor, size) = self
            .core
            .monitors()
            .iter()
            .enumerate()
            .filter(|(_, m)| crate::platform::is_fullscreen(shape, m.size, None))
            .max_by_key(|(index, _)| (Some(*index) == own, std::cmp::Reverse(*index)))
            .map(|(index, m)| (index, m.size))?;
        let window = self.core.window(id)?;
        if self.core.rules.keeps_fullscreen_tiled(&window.info()) {
            return None;
        }
        let placed = self
            .core
            .locate_window(id)
            .and_then(|(monitor, workspace)| {
                self.layout_for(monitor, workspace)
                    .into_iter()
                    .find(|(other, _)| *other == hwnd)
                    .map(|(_, rect)| rect)
            });
        crate::platform::is_fullscreen(shape, size, placed).then_some(monitor)
    }

    /// Asks every held window again, after something the answer depends on
    /// changed underneath it: the monitors, or the configuration.
    ///
    /// A game that changed the display mode is still fullscreen on the new
    /// size, and one that is not any more, or that a reload now keeps tiled,
    /// gives its monitor back like any other.
    ///
    /// Answers the monitors that were given back.
    fn recheck_fullscreen(&mut self, why: &str) -> Vec<usize> {
        let mut let_go = Vec::new();
        for hwnd in self.fullscreen.keys().copied().collect::<Vec<_>>() {
            self.fullscreen.remove(&hwnd);
            if let Some(monitor) = self.fullscreen_monitor(hwnd) {
                self.fullscreen.insert(hwnd, monitor);
            } else if let Some((monitor, _)) = self.core.locate_window(window_id(hwnd)) {
                tracing::info!(%hwnd, monitor, why, "a fullscreen window let go of its monitor");
                self.defer_monitor_retile(monitor);
                let_go.push(monitor);
            }
        }
        // Windows gives a window its new size before it says that the displays
        // changed, so one that fills a screen can have gone unnoticed. Exactly
        // fills: a tile of a larger screen covers a smaller one as well.
        for hwnd in self.core.visible_window_ids().into_iter().map(handle) {
            let fills = !self.fullscreen.contains_key(&hwnd)
                && self
                    .platform
                    .window_shape(hwnd)
                    .is_some_and(|shape| self.core.monitors().iter().any(|m| m.size == shape.rect));
            if fills {
                self.follow_fullscreen(hwnd);
            }
        }
        self.settle_tiles();
        let_go
    }

    /// Whether a fullscreen window holds this monitor right now.
    ///
    /// Only while the window is on screen: one on a workspace the user has
    /// switched away from is cloaked, and holding its monitor then would stop
    /// the workspace they switched to from ever being tiled.
    fn is_frozen(&self, monitor: usize) -> bool {
        self.fullscreen.iter().any(|(hwnd, held)| {
            *held == monitor
                && self
                    .core
                    .locate_window(window_id(*hwnd))
                    .is_some_and(|(at, workspace)| {
                        self.core
                            .monitors()
                            .get(at)
                            .is_some_and(|m| m.focused_workspace_idx() == workspace)
                    })
        })
    }

    /// The foreground window, when it has taken its monitor over.
    ///
    /// A managed one counts when Mochi holds its monitor for it, so a window
    /// in monocle or one a rule keeps tiled does not. One Mochi does not manage,
    /// an ignored or elevated game, is read from its shape; the desktop and the
    /// shell cover a monitor too and are left out.
    fn fullscreen_in_front(&self) -> Option<Hwnd> {
        if !self.core.fullscreen_passthrough {
            return None;
        }
        let front = self.platform.foreground_window()?;
        if self.core.is_managed(window_id(front)) {
            return self.fullscreen.contains_key(&front).then_some(front);
        }
        let shape = self.platform.window_shape(front)?;
        if !self
            .core
            .monitors()
            .iter()
            .any(|m| crate::platform::is_fullscreen(shape, m.size, None))
        {
            return None;
        }
        let info = self.platform.window_info(front).ok()?;
        let kept_tiled = self
            .core
            .rules
            .keeps_fullscreen_tiled(&core_window(&info).info());
        (!is_shell(&info) && !kept_tiled).then_some(front)
    }

    /// Reads whether a managed window is fullscreen and follows the change.
    ///
    /// Returns true while it is. Runs while paused as well, so that coming out
    /// of a pause or game mode never pulls a game that is still fullscreen
    /// back into its tile.
    fn follow_fullscreen(&mut self, hwnd: Hwnd) -> bool {
        let now = self.fullscreen_monitor(hwnd);
        let before = self.fullscreen.get(&hwnd).copied();
        if now == before {
            self.settle_tile(hwnd);
            return now.is_some();
        }
        match now {
            Some(monitor) => {
                tracing::info!(%hwnd, monitor, "a window went fullscreen, leaving its monitor alone");
                self.fullscreen.insert(hwnd, monitor);
                self.visuals.stop_moving(hwnd);
                if self.just_appeared(hwnd) {
                    self.float_for_life(hwnd);
                }
                if let Some(old) = before {
                    self.defer_monitor_retile(old);
                }
                self.redraw_visuals();
            }
            None => self.release_fullscreen(hwnd, "left fullscreen"),
        }
        self.settle_tile(hwnd);
        now.is_some()
    }

    /// Files a window under the screen it covers, and gives one that was a tile
    /// its tile back once it covers none.
    ///
    /// Left with its own screen, it was hidden by a switch there and stayed
    /// through one on the screen it covers.
    fn settle_tile(&mut self, hwnd: Hwnd) {
        let covers = self.fullscreen.get(&hwnd).copied();
        let away = self.homes.contains_key(&hwnd);
        if (covers.is_none() && !away)
            || self.core.is_paused
            || self.we_hid(hwnd)
            || self.scratchpad_holding(hwnd).is_some()
        {
            return;
        }
        let id = window_id(hwnd);
        let Some((at, _)) = self.core.locate_window(id) else {
            return;
        };
        let Some(screen) = covers.filter(|screen| self.home_of(hwnd) != Some(*screen)) else {
            self.bring_home(hwnd, at);
            return;
        };
        let before = self.focus();
        let changes = if at == screen {
            // Minimized and restored, it was taken in as a tile of this screen.
            if !away || self.is_floating(id) || self.core.is_tiled_by_hand(id) {
                return;
            }
            self.core.float_window(id)
        } else {
            let home = self
                .core
                .monitors()
                .get(at)
                .map(|m| (m.id, m.device.clone()));
            let in_front = self.platform.foreground_window() == Some(hwnd);
            self.core
                .lend_tile(
                    id,
                    screen,
                    in_front,
                    self.homes.values().map(|home| &home.place),
                )
                .map(|(changes, place)| {
                    if !away && let (Some((monitor, device)), Some(place)) = (home, place) {
                        self.homes.insert(
                            hwnd,
                            Home {
                                monitor,
                                device,
                                place,
                            },
                        );
                    }
                    changes
                })
        };
        match changes {
            Ok(changes) => {
                tracing::info!(%hwnd, screen, "filing a fullscreen window under the screen it covers");
                self.apply_and_retile_later(changes);
                self.announce(before);
            }
            Err(e) => tracing::debug!(%hwnd, error = %e, "could not file a fullscreen window"),
        }
    }

    /// The screen a tile that is away goes back to, while it is there.
    fn home_of(&self, hwnd: Hwnd) -> Option<usize> {
        let home = self.homes.get(&hwnd)?;
        self.core.monitor_idx_for_id(home.monitor).or_else(|| {
            self.core
                .monitors()
                .iter()
                .position(|m| !m.device.is_empty() && m.device == home.device)
        })
    }

    /// Gives a window its tile back, or one where it is when its screen is gone.
    fn bring_home(&mut self, hwnd: Hwnd, at: usize) {
        let to = self.home_of(hwnd);
        let Some(home) = self.homes.remove(&hwnd) else {
            return;
        };
        // Lent as a tile, so the user has floated it since.
        if self.core.is_floated_by_hand(window_id(hwnd)) {
            return;
        }
        let in_front = self.platform.foreground_window() == Some(hwnd);
        let before = self.focus();
        let place = to.map(|_| &home.place);
        match self
            .core
            .return_tile(window_id(hwnd), to.unwrap_or(at), place, in_front)
        {
            Ok(changes) => {
                tracing::info!(%hwnd, "a tile is back from its fullscreen on another screen");
                self.apply_and_retile_later(changes);
                self.announce(before);
            }
            Err(e) => tracing::debug!(%hwnd, error = %e, "could not bring a tile back"),
        }
    }

    /// Applies the changes and lays out a beat later: the window is still
    /// changing its size, and it can have moved because a screen went that
    /// Mochi has not heard of yet.
    fn apply_and_retile_later(&mut self, mut changes: Changes) {
        for target in std::mem::take(&mut changes.retiled) {
            self.defer_monitor_retile(target.monitor);
        }
        self.apply_changes(changes);
    }

    /// Settles what went fullscreen or left it during a pause.
    fn settle_tiles(&mut self) {
        for hwnd in std::mem::take(&mut self.floats_owed) {
            let id = window_id(hwnd);
            if self.core.is_managed(id) && !self.is_floating(id) {
                self.float_for_life(hwnd);
            }
        }
        let windows: BTreeSet<Hwnd> = self
            .fullscreen
            .keys()
            .chain(self.homes.keys())
            .copied()
            .collect();
        for hwnd in windows {
            self.settle_tile(hwnd);
        }
    }

    /// Whether the window appeared less than [`DISPLAY_SETTLE`] ago.
    fn just_appeared(&self, hwnd: Hwnd) -> bool {
        self.appeared
            .get(&hwnd)
            .is_some_and(|at| at.elapsed() < DISPLAY_SETTLE)
    }

    /// Whether the window is managed and sits among its workspace's floating windows.
    fn is_floating(&self, id: WindowId) -> bool {
        self.core
            .locate_window(id)
            .is_some_and(|(monitor, workspace)| {
                self.core.workspace(monitor, workspace).is_ok_and(|target| {
                    target.floating_windows().position(|w| w.id == id).is_some()
                })
            })
    }

    /// Takes a window that was fullscreen from its start out of the layout.
    ///
    /// A game opens fullscreen, or switches to it straight after its window
    /// appears, and drops out of it for a moment whenever it changes the
    /// display mode. A tile handed to it then pulls the game into a quarter of
    /// the screen. A window that was tiled first and went fullscreen later, a
    /// video in a browser, is not touched and goes back to its tile.
    fn float_for_life(&mut self, hwnd: Hwnd) {
        if self.core.is_tiled_by_hand(window_id(hwnd)) {
            return;
        }
        self.appeared.remove(&hwnd);
        self.floats_for_life.insert(hwnd);
        if self.core.is_paused {
            // The model refuses every change while paused.
            self.floats_owed.insert(hwnd);
            return;
        }
        match self.core.float_window(window_id(hwnd)) {
            Ok(changes) => {
                tracing::info!(%hwnd, "fullscreen from its start, floating from now on");
                self.apply_changes(changes);
            }
            Err(e) => tracing::debug!(%hwnd, error = %e, "could not float a fullscreen window"),
        }
    }

    /// Gives a monitor back after its fullscreen window left, a beat later.
    fn release_fullscreen(&mut self, hwnd: Hwnd, why: &str) {
        if let Some(monitor) = self.fullscreen.remove(&hwnd) {
            tracing::info!(%hwnd, monitor, why, "a fullscreen window let go of its monitor");
            self.defer_monitor_retile(monitor);
        }
    }

    /// Retiles one monitor a beat from now, on the loop.
    ///
    /// The same wait as [`WindowManager::defer_retile`], for the same reason:
    /// a game leaving fullscreen resizes itself over several frames, and a
    /// tile given in the middle of that is overwritten by the next one. Sent by
    /// handle rather than index, because a display change in between reorders
    /// the indices.
    fn defer_monitor_retile(&self, monitor: usize) {
        let Some(id) = self.core.monitors().get(monitor).map(|m| m.id) else {
            return;
        };
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            std::thread::sleep(SLOW_APPLICATION_SETTLE);
            let _ = tx.send(Event::RetileMonitor(id));
        });
    }

    /// Sends the loop an event after a wait, from a thread of its own.
    ///
    /// The loop owns every piece of state and must never sleep, the same
    /// reason [`WindowManager::defer_retile`] gives.
    fn send_later(&self, wait: std::time::Duration, event: Event) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            std::thread::sleep(wait);
            // The loop has ended; there is nothing left to tell.
            let _ = tx.send(event);
        });
    }

    /// Redraws the browser engine windows once the displays stop changing.
    fn redraw_once_settled(&mut self) {
        self.display_changes += 1;
        let change = self.display_changes;
        self.send_later(
            DISPLAY_SETTLE,
            Event::Redraw(Redraw::DisplaysSettled(change)),
        );
    }

    fn on_redraw(&mut self, step: Redraw) {
        match step {
            // Another display change came after this one and has its own wait.
            Redraw::DisplaysSettled(change) if change != self.display_changes => {}
            Redraw::DisplaysSettled(_) => self.redraw_after_display_change(),
            Redraw::Restore(batch) => self.finish_redraw(batch),
            Redraw::Shown(hwnd) => {
                // Still on screen and still worth it: the user may have moved
                // on, minimized it or closed it in the meantime.
                match self.platform.window_info(hwnd) {
                    Ok(info) if self.wants_redraw(&info) => self.start_redraw(vec![hwnd]),
                    _ => {}
                }
            }
        }
    }

    /// Minimizes and restores every browser engine window a display change may
    /// have left without its content. See [`Redraw`].
    ///
    /// Every such window on the desktop, not only the managed ones: an
    /// application Mochi leaves alone loses its content all the same. Windows
    /// Mochi has off screen cannot be redrawn while hidden, so each is owed
    /// the redraw for the moment it comes back.
    fn redraw_after_display_change(&mut self) {
        // Paused, or in game mode, which pauses: nothing on the desktop moves.
        if self.core.is_paused {
            return;
        }
        let windows = match self.platform.windows() {
            Ok(windows) => windows,
            Err(e) => {
                tracing::error!(error = %e, "could not enumerate the windows to redraw");
                return;
            }
        };
        let mut now = Vec::new();
        for info in &windows {
            if !is_browser_engine(&info.class) {
                continue;
            }
            if self.we_hid(info.hwnd) {
                self.redraw_owed.insert(info.hwnd);
            } else if self.wants_redraw(info) {
                now.push(info.hwnd);
            }
        }
        tracing::info!(
            now = now.len(),
            owed = self.redraw_owed.len(),
            "redrawing browser engine windows after a display change"
        );
        self.start_redraw(now);
    }

    /// Whether a window on screen gets the redraw.
    ///
    /// A window the user can see and Mochi is allowed to touch; one the user
    /// minimized stays that way.
    ///
    /// A window holding a whole monitor is included on purpose. Frameless
    /// applications maximized over a screen are held as
    /// fullscreen and lose their content like any other, and a video that
    /// drops out of fullscreen costs less than a screen showing nothing.
    fn wants_redraw(&self, info: &WindowInfo) -> bool {
        is_browser_engine(&info.class) && !info.minimized && info.is_manageable()
    }

    /// Minimizes `windows` and has them restored a moment later, without
    /// activating anything, so the keyboard stays where the user has it.
    ///
    /// The restore that leaves the activation alone brings a maximized window
    /// back at its normal size. So a maximized one that still holds the
    /// keyboard once its minimize has landed gets the restore that keeps its
    /// maximize, which moves nothing.
    fn start_redraw(&mut self, windows: Vec<Hwnd>) {
        if windows.is_empty() {
            return;
        }
        let mut minimized = Vec::new();
        let mut maximized = HashSet::new();
        for hwnd in windows {
            // Marked first. The minimize comes back as an event, and this is
            // what tells that handler the minimize was Mochi's own, so the
            // window keeps its place in the layout.
            self.ask([hwnd]);
            self.minimized.insert(hwnd);
            // Read before the minimize: a minimized window reads as not maximized.
            let was_maximized = self.platform.is_maximized(hwnd);
            match self.platform.show(hwnd, ShowState::MinimizeNoActivate) {
                Ok(()) => {
                    self.minimize_unseen.insert(hwnd);
                    minimized.push(hwnd);
                    if was_maximized {
                        maximized.insert(hwnd);
                    }
                }
                Err(e) => {
                    self.minimized.remove(&hwnd);
                    tracing::debug!(%hwnd, error = %e, "could not minimize a window to redraw it");
                }
            }
        }
        if minimized.is_empty() {
            return;
        }
        self.next_redraw += 1;
        let batch = self.next_redraw;
        self.redraws.insert(
            batch,
            RedrawBatch {
                windows: minimized,
                maximized,
            },
        );
        self.send_later(REDRAW_MINIMIZED_FOR, Event::Redraw(Redraw::Restore(batch)));
    }

    /// Restores the windows of one redraw.
    fn finish_redraw(&mut self, batch: u64) {
        let Some(redraw) = self.redraws.remove(&batch) else {
            return;
        };
        let mut lost_maximize = Vec::new();
        for &hwnd in &redraw.windows {
            // Put away since. Only under a cloak can it be restored unseen;
            // the other two ways restore it when it is shown again.
            if self.is_put_away(hwnd)
                && record(&self.hidden).behaviour_of(hwnd) != Some(HidingBehaviour::Cloak)
            {
                self.minimized.remove(&hwnd);
                continue;
            }
            self.ask([hwnd]);
            // Only once its minimize has landed: a restore queued behind a busy window could activate it after the user moved on.
            let state = if redraw.maximized.contains(&hwnd)
                && !self.minimize_unseen.contains(&hwnd)
                && self.platform.is_minimized(hwnd)
            {
                self.restore_state(hwnd).0
            } else {
                ShowState::RestoreNoActivate
            };
            match self.platform.show(hwnd, state) {
                Ok(()) => {
                    self.note_return(hwnd, false);
                    if redraw.maximized.contains(&hwnd) && state == ShowState::RestoreNoActivate {
                        lost_maximize.push(hwnd);
                    }
                }
                Err(e) => tracing::debug!(%hwnd, error = %e, "could not restore a redrawn window"),
            }
            // The restore's own event clears this as well. Clearing it here
            // too means a window that refused leaves no claim behind that
            // would make the user's next minimize of it look like Mochi's.
            self.minimized.remove(&hwnd);
        }
        // At normal size now, so the model must not go on hiding what is behind
        // them. `follow_external_maximize` sees only the focused window.
        for hwnd in lost_maximize {
            match self.core.release_maximize(window_id(hwnd)) {
                Ok(changes) => self.apply_changes(changes),
                Err(e) => tracing::debug!(%hwnd, error = %e, "could not release the maximize"),
            }
        }
        self.lay_out_arrivals();
    }

    /// Lays out the workspace on screen on one monitor, and nothing else.
    fn retile_monitor(&mut self, id: isize) {
        let Some(monitor) = self.core.monitor_idx_for_id(id) else {
            return;
        };
        // Taken over again in the meantime, by the same window or another.
        if self.is_frozen(monitor) {
            return;
        }
        let workspace = self
            .core
            .monitors()
            .get(monitor)
            .map_or(0, Monitor::focused_workspace_idx);
        tracing::debug!(
            monitor,
            workspace,
            "retiling a monitor a fullscreen window let go of"
        );
        // Paused, `apply_changes` touches nothing, which is right.
        self.apply_changes(Changes::none().retile(monitor, workspace));
    }

    /// Every window holding a monitor, for `mochic state`.
    ///
    /// `frozen` is false for one on a workspace nobody is looking at: it
    /// holds its monitor again the moment its workspace is shown.
    fn fullscreen_json(&self) -> serde_json::Value {
        self.fullscreen
            .iter()
            .map(|(hwnd, monitor)| {
                serde_json::json!({
                    "window": hwnd.as_i64(),
                    "monitor": monitor,
                    "frozen": self.is_frozen(*monitor),
                })
            })
            .collect()
    }

    /// Hands the borders and the fading the desktop as it is now.
    fn redraw_visuals(&mut self) {
        // Paused means the visuals are off the desktop on purpose.
        if !self.core.is_paused {
            self.draw();
        }
    }

    fn we_hid(&self, hwnd: Hwnd) -> bool {
        record(&self.hidden).contains(hwnd)
    }

    /// Whether a destroy is an application closing to the tray rather than a
    /// window that is gone.
    ///
    /// Both halves are needed. `tray_and_multi_window_applications` names the
    /// applications that keep a hidden window alive when they are "closed",
    /// and the platform says whether this particular handle is one of those or
    /// really dead: quitting such an application for good destroys its window
    /// like anything else, and a dead handle left in the routing ledger is
    /// inherited by whatever window Windows hands the value to next.
    fn lives_in_the_tray(&self, hwnd: Hwnd) -> bool {
        let Some(window) = self.core.window(window_id(hwnd)) else {
            return false;
        };
        self.core.rules.is_tray_or_multi_window(&window.info())
            && self.platform.window_info(hwnd).is_ok()
    }

    /// A window was created, shown or uncloaked.
    fn window_appeared(&mut self, hwnd: Hwnd) {
        self.take_in(hwnd, false);
    }

    /// A window came back from a minimize.
    ///
    /// This is the one way back into the layout for a window the user
    /// minimized, so it does not ask whether the window still reads iconic:
    /// it may, while it reports the restore.
    fn window_restored(&mut self, hwnd: Hwnd) {
        self.minimized.remove(&hwnd);
        let id = window_id(hwnd);
        let was_managed = self.core.is_managed(id);
        self.take_in(hwnd, true);
        if self.core.is_managed(id) {
            self.note_return(hwnd, !was_managed);
            self.lay_out_arrivals();
            self.place_the_stranded();
        }
    }

    /// Manages `hwnd` if it is not managed yet and the rules take it.
    fn take_in(&mut self, hwnd: Hwnd, restoring: bool) {
        self.note_game_in_a_pause(hwnd);
        if self.core.is_paused || self.core.is_managed(window_id(hwnd)) {
            return;
        }
        // Its own uncloak comes back as an event too, and a scratchpad is
        // never anything but a scratchpad while it is held.
        if self.scratchpad_holding(hwnd).is_some() {
            return;
        }
        let Ok(info) = self.platform.window_info(hwnd) else {
            return;
        };
        // A minimized window stays down until it is restored. Many keep
        // raising events while iconic, a title that changes every second, a
        // show, a focus, and managing one lays it out, which restores it onto
        // the screen. Its own reading decides rather than the minimized
        // record, so a lost restore event cannot keep a window out for good.
        if info.minimized && !restoring {
            return;
        }
        if !self.is_candidate(&info) {
            return;
        }
        if !restoring {
            self.appeared.retain(|_, at| at.elapsed() < DISPLAY_SETTLE);
            self.appeared.insert(hwnd, std::time::Instant::now());
        }
        self.manage(&info);
    }

    /// Notes a window that opens fullscreen while Mochi is paused, or goes there
    /// straight after: it is taken in at the end of the pause and is a game all
    /// the same.
    fn note_game_in_a_pause(&mut self, hwnd: Hwnd) {
        // One that was managed before the pause is no new window.
        if !self.core.is_paused
            || !self.core.fullscreen_passthrough
            || self.core.is_managed(window_id(hwnd))
            || !self.just_appeared(hwnd)
        {
            return;
        }
        let Some(shape) = self.platform.window_shape(hwnd) else {
            return;
        };
        let covers = self
            .core
            .monitors()
            .iter()
            .any(|m| crate::platform::is_fullscreen(shape, m.size, None));
        if covers
            && let Ok(info) = self.platform.window_info(hwnd)
            && !self
                .core
                .rules
                .keeps_fullscreen_tiled(&core_window(&info).info())
        {
            self.floats_for_life.insert(hwnd);
        }
    }

    /// Whether a window Mochi put away has lost the keyboard again by the time
    /// its message is read. Following it all the same calls its workspace, that
    /// puts the next window away, and two workspaces call each other for ever.
    fn is_old_news(&self, hwnd: Hwnd) -> bool {
        if !self.is_put_away(hwnd) || !self.core.is_managed(window_id(hwnd)) {
            return false;
        }
        let Some(front) = self.platform.foreground_window().filter(|f| *f != hwnd) else {
            return false;
        };
        // A dialog of its own has the keyboard for it. Some are drawn by a
        // process of their own, such as the file picker, and only name their owner.
        let owner = |hwnd: &Hwnd| self.platform.window_info(*hwnd).ok()?.owner;
        if std::iter::successors(Some(front), owner)
            .take(8)
            .any(|w| w == hwnd)
        {
            return false;
        }
        let pid = |hwnd| self.platform.window_info(hwnd).ok().map(|info| info.pid);
        self.core.is_managed(window_id(front)) || pid(front) != pid(hwnd)
    }

    /// A window took the foreground.
    fn window_focused(&mut self, hwnd: Hwnd) {
        if self.is_old_news(hwnd) {
            tracing::debug!(%hwnd, "put away, and the keyboard is elsewhere by now");
            // Whoever brought it back has left it: it stands over the workspace
            // in view. One still hidden is not touched.
            // In a pause nothing moves, its end sees to it.
            if !self.core.is_paused {
                self.hide_window(hwnd);
            }
            return;
        }
        let previous = self.foreground.replace(hwnd);
        self.scratchpad_lost_focus(previous, hwnd);
        if self.scratchpad_holding(hwnd).is_some() {
            // Not in the model, so there is nothing to point it at. A bar
            // still hears where the keyboard went, the way it does for any
            // window Mochi does not tile, and the borders move onto it.
            let window = self.platform.window_info(hwnd).ok();
            self.notify(NotificationEvent::FocusChange {
                window: window.as_ref().map(window_ref),
            });
            self.draw_visuals();
            return;
        }
        let id = window_id(hwnd);

        if !self.core.is_managed(id) {
            // Some applications show their window and only then activate it.
            self.window_appeared(hwnd);
            if !self.core.is_managed(id) {
                let window = self.platform.window_info(hwnd).ok();
                self.notify(NotificationEvent::FocusChange {
                    window: window.as_ref().map(window_ref),
                });
                return;
            }
        }

        let before = self.focus();
        match self.core.focus_window(id) {
            Ok(mut changes) => {
                // It already has the foreground; asking Windows again would
                // only fight whatever gave it to the window in the first place.
                changes.focus = None;
                changes.warp_mouse_to = None;
                self.apply_changes(changes);
                // A click on another window of the same workspace moves the
                // model's focus and nothing else: nothing to retile, show or
                // hide, and the focus was just taken out above. That leaves a
                // change set `apply_changes` returns on straight away, so the
                // borders were never told and the focused one stayed on the
                // window the user had just left.
                self.draw_visuals();
            }
            Err(e) => tracing::debug!(%hwnd, error = %e, "could not follow the foreground"),
        }
        // One that refused to leave its maximize is only followed in front.
        self.follow_arrivals();
        self.announce(before);
        // One that was hidden when it changed screens could not follow then.
        self.settle_tile(hwnd);
    }

    /// The user let go of a title bar or a resize grip.
    ///
    /// A tiled window that was dragged onto another tile swaps with it, one
    /// dragged onto another monitor moves there, and anything else snaps back
    /// to where the layout wants it. A resize only ever snaps back: the cursor
    /// lets go of a grip on the window's own edge, and where that edge ended
    /// up says nothing about where the user wants the window.
    fn window_dropped(&mut self, hwnd: Hwnd) {
        let started = self
            .drag_start
            .take()
            .filter(|&(dragged, _)| dragged == hwnd);
        let id = window_id(hwnd);
        let Some((monitor, workspace)) = self.core.locate_window(id) else {
            return;
        };
        // Paused, the model must not change: a swap would show up at unpause.
        if self.core.is_paused {
            return;
        }
        // A floating window keeps whatever the user did to it.
        if self.is_floating(id) {
            if let Ok(info) = self.platform.window_info(hwnd) {
                self.refile_floating(&info);
            }
            self.follow_external_maximize(hwnd);
            return;
        }
        // Taken out of view while it was in the hand: focusing it would bring
        // its workspace back, with every window there still hidden.
        if !self.core.visible_window_ids().contains(&id) {
            return;
        }

        let resized = started.is_some_and(|(_, before)| {
            self.platform
                .visible_frame(hwnd)
                .is_some_and(|after| was_resized(before, after))
        });
        if resized {
            tracing::debug!(%hwnd, "a tile was resized, putting it back");
            self.retile();
            return;
        }

        let Ok((x, y)) = self.platform.cursor_position() else {
            self.retile();
            return;
        };

        let before = self.focus();
        let dropped_on = self.core.monitor_idx_at(x, y);
        let changes = match dropped_on {
            Some(target) if target != monitor => {
                let _ = self.core.focus_window(id);
                match self.core.move_to_monitor(target, true) {
                    // A refused move still has to put the window back in its tile.
                    Ok(changes) if changes.is_empty() => self.core.retile(),
                    moved => moved,
                }
            }
            Some(_) => {
                let source = self
                    .core
                    .workspace(monitor, workspace)
                    .ok()
                    .and_then(|w| w.container_idx_for_window(id));
                let under_cursor = self
                    .core
                    .workspace(monitor, workspace)
                    .ok()
                    .and_then(|w| w.latest_tiles().iter().position(|r| r.contains(x, y)));
                match (source, under_cursor) {
                    (Some(from), Some(onto)) if from != onto => {
                        let _ = self.core.focus_window(id);
                        if let Ok(target) = self.core.workspace_mut(monitor, workspace) {
                            target.swap_focused_container(onto);
                        }
                        tracing::debug!(%hwnd, from, onto, "swapped two tiles by drag");
                        self.core.retile()
                    }
                    _ => self.core.retile(),
                }
            }
            None => self.core.retile(),
        };

        match changes {
            Ok(changes) => self.apply_changes(changes),
            Err(e) => tracing::debug!(%hwnd, error = %e, "could not settle a dropped window"),
        }
        self.announce(before);
    }

    /// A window changed its title.
    ///
    /// Two things depend on it: an application that opens its window before it
    /// has a title is only manageable once the title arrives, and a rule that
    /// matches on the title has to be re-asked when the title changes.
    fn window_renamed(&mut self, hwnd: Hwnd) {
        let Ok(info) = self.platform.window_info(hwnd) else {
            return;
        };
        let id = window_id(hwnd);

        if !self.core.is_managed(id) {
            if !info.title.trim().is_empty() {
                self.window_appeared(hwnd);
            }
            return;
        }

        // Windows Terminal opens its window under its own name and only then
        // takes the `--title` it was given, so the window a scratchpad started
        // has usually been tiled before its title could match.
        if self.claim_for_waiting_scratchpad(&info) {
            return;
        }

        self.set_title(id, &info.title);
        match self.core.rules.decide(&rule_info(&info)) {
            RuleDecision::Ignore => self.unmanage(hwnd, "an ignore rule started matching"),
            RuleDecision::Float if !self.core.is_tiled_by_hand(id) => {
                let before = self.focus();
                match self.core.float_window(id) {
                    Ok(changes) => {
                        self.apply_changes(changes);
                        self.announce(before);
                    }
                    Err(e) => tracing::debug!(%hwnd, error = %e, "could not float"),
                }
            }
            RuleDecision::Float | RuleDecision::Tile => self.contents_changed(&info, id),
        }
    }

    /// A window that reuses itself was given different contents.
    ///
    /// `object_name_change_applications` names the applications that open a
    /// new document in the window they already have: nothing is created, the
    /// title simply changes. The workspace routing is written against the
    /// document, and for every other application it is asked when the window
    /// appears, so for these the title change is the moment to ask it again.
    ///
    /// Two things are deliberately not done here. `initial_workspace_rules`
    /// are not asked, because this window has been routed once already and
    /// that is the whole meaning of them; `routed_by_rule` skips them for the
    /// same reason `destination` does. And a window that is off screen is left
    /// alone: Mochi hid it, the model does not know that, and moving it onto a
    /// visible workspace would tile a hole where a cloaked window is.
    fn contents_changed(&mut self, info: &WindowInfo, id: WindowId) {
        if self.core.is_paused || !self.core.rules.changes_object_name(&rule_info(info)) {
            return;
        }
        let Some(window) = self.core.window(id).cloned() else {
            return;
        };
        let Some(here) = self.core.locate_window(id) else {
            return;
        };
        let Some(there) = self.routed_by_rule(info, &window) else {
            return;
        };
        // A floating window is where the user or its program put it.
        if there == here || self.we_hid(info.hwnd) || self.is_floating(id) {
            return;
        }

        let before = self.focus();
        match self.core.remove_window(id) {
            // The workspace it came from closes the gap straight away; the
            // window itself is placed by the change set the add hands back.
            Ok(changes) => self.apply_changes(changes),
            Err(e) => {
                tracing::debug!(hwnd = %info.hwnd, error = %e, "could not move a renamed window");
                return;
            }
        }
        match self.core.add_window_to(there.0, there.1, window) {
            Ok(changes) => {
                tracing::info!(
                    hwnd = %info.hwnd,
                    title = %info.title,
                    monitor = there.0,
                    workspace = there.1,
                    "a workspace rule matched the new contents of a reused window"
                );
                self.apply_changes(changes);
                self.announce(before);
            }
            Err(e) => {
                tracing::warn!(hwnd = %info.hwnd, error = %e, "could not route a renamed window");
            }
        }
    }

    /// Writes a fresh title into the model's cache.
    fn set_title(&mut self, id: WindowId, title: &str) {
        let Some((monitor, workspace)) = self.core.locate_window(id) else {
            return;
        };
        let Ok(target) = self.core.workspace_mut(monitor, workspace) else {
            return;
        };
        // Through `refresh_window`, which also reaches a monocled or maximized window.
        if let Some(mut window) = target.window(id).cloned() {
            title.clone_into(&mut window.title);
            target.refresh_window(&window);
        }
    }

    /// A display was attached, detached, resized or rescaled.
    ///
    /// The monitor ring is rebuilt rather than replaced, so a monitor that is
    /// still there keeps its workspaces, its layouts and its padding. Monitors
    /// that went away hand their windows to the first remaining monitor, on the
    /// same workspace index, and get them back when they return.
    fn on_monitor_event(&mut self, kind: MonitorEventKind) {
        tracing::info!(event = kind.as_str(), "monitor event");
        let Ok(monitors) = self.platform.monitors() else {
            tracing::error!("could not enumerate the monitors");
            return;
        };
        let before = self.focus();
        let let_go = self.rebuild_monitors(&monitors, Some(before));
        // Before the retile, so the layout pass it triggers hands every border
        // to its window again. A display change can leave a window on exactly
        // the rectangle it already had while the DPI under it changed, and the
        // per-pass diff would see an unchanged spec and send nothing, leaving
        // the frame drawn at the old screen's measurements.
        self.visuals.invalidate_borders();
        self.notify(NotificationEvent::MonitorsChanged {
            count: self.core.monitors().len(),
        });
        match self.core.retile() {
            Ok(mut changes) => {
                // A game that has just set another resolution covers the screen
                // a moment later. These are laid out a beat from now.
                changes.retiled.retain(|at| !let_go.contains(&at.monitor));
                self.apply_changes(changes);
            }
            Err(e) => tracing::error!(error = %e, "could not retile"),
        }
        self.place_the_stranded();
        self.fetch_all_from_nowhere();
        if kind == MonitorEventKind::DisplayChange {
            self.redraw_once_settled();
        }
    }

    /// Gives a tile that lies on no screen its place on one a fullscreen window
    /// holds, and leaves the others there alone. It would stay out of reach until that window is done.
    fn place_the_stranded(&self) {
        let screens = self.core.monitors();
        let mut stranded = Vec::new();
        for (index, screen) in screens.iter().enumerate() {
            // Any other screen has just been laid out, or is about to be.
            if !self.is_frozen(index) {
                continue;
            }
            stranded.extend(
                self.layout_for(index, screen.focused_workspace_idx())
                    .into_iter()
                    .filter(|(hwnd, _)| {
                        !self.fullscreen.contains_key(hwnd)
                            && !self.we_hid(*hwnd)
                            && self.platform.window_info(*hwnd).is_ok_and(|info| {
                                !info.minimized
                                    && !screens.iter().any(|m| m.size.intersects(&info.rect))
                            })
                    }),
            );
        }
        self.apply_layout(&stranded);
    }

    /// Strikes a window that is about to leave the layout from every lost
    /// screen, unless it still is where the loss of that screen put it. Later
    /// nothing tells that the user had sent it elsewhere.
    fn forget_way_home(&mut self, id: WindowId) {
        let here = self.core.locate_window(id);
        for at in 0..self.lost.len() {
            let onto = lost::whereabouts(&self.lost, self.lost[at].onto);
            let workspaces = self.lost[at].screen.workspaces_mut();
            for (idx, workspace) in workspaces.iter_mut().enumerate() {
                if here != onto.map(|monitor| (monitor, idx)) {
                    workspace.remove_window(id);
                }
            }
        }
    }

    /// Takes the screens that are back out of the lost ones, each with the
    /// windows that still are where its loss put them. What the user closed or
    /// sent elsewhere since stays as it is.
    fn take_back(
        &mut self,
        origins: &[Origin],
        ring: &mut [Option<Monitor>],
    ) -> BTreeMap<usize, LostScreen> {
        // The one gone longest first: a screen that went later held its windows
        // as well by then, and they are not its own.
        let mut back = BTreeMap::new();
        for at in 0..self.lost.len() {
            if origins.contains(&Origin::Lost(at)) {
                let onto = lost::whereabouts(&self.lost, self.lost[at].onto);
                back.insert(at, onto);
            }
        }
        let mut returned = BTreeMap::new();
        for at in back.keys().rev() {
            returned.insert(*at, self.lost.remove(*at));
        }
        let mut down = HashMap::new();
        for (at, onto) in back {
            let Some(home) = returned.get_mut(&at) else {
                continue;
            };
            // Another screen can go on being where the windows of this one went.
            let mut landing = onto
                .and_then(|idx| ring.get_mut(idx))
                .and_then(Option::as_mut);
            let mut count = 0;
            let key = home.key;
            for (idx, workspace) in home.screen.workspaces_mut().iter_mut().enumerate() {
                if workspace.is_maximized() {
                    // Its window took a tile where it went.
                    workspace.toggle_maximize();
                }
                for window in workspace.all_window_ids().collect::<Vec<_>>() {
                    let there = landing
                        .as_mut()
                        .and_then(|screen| screen.workspaces_mut().get_mut(idx))
                        .and_then(|from| {
                            let floats = from.floating_windows().iter().any(|w| w.id == window);
                            from.remove_window(window).map(|now| (now, floats))
                        });
                    let Some((now, floats)) = there else {
                        // Down for a redraw, it never left the layout: only the user's minimize is.
                        let redrawn = self
                            .redraws
                            .values()
                            .any(|redraw| redraw.windows.contains(&handle(window)));
                        if self.minimized.contains(&handle(window)) && !redrawn {
                            down.entry(handle(window)).or_insert((key, idx));
                        }
                        workspace.remove_window(window);
                        continue;
                    };
                    count += 1;
                    workspace.refresh_window(&now);
                    // Floated or tiled by hand in the meantime, it stays so.
                    let floated = workspace.floating_windows().iter().any(|w| w.id == window);
                    if floats && !floated {
                        workspace.float_window(window);
                    } else if floated && !floats {
                        workspace.remove_window(window);
                        workspace.add_window(now);
                    }
                }
            }
            tracing::info!(count, "a screen is back, and its windows with it");
        }
        // A screen lost later held these windows only because they had come to
        // it, so it has no say in where they belong. One lost earlier has.
        for (hwnd, (home, workspace)) in down {
            self.homeward.insert(hwnd, (Onto::Lost(home), workspace));
            for other in self.lost.iter_mut().filter(|other| other.key > home) {
                for workspace in other.screen.workspaces_mut().iter_mut() {
                    workspace.remove_window(window_id(hwnd));
                }
            }
        }
        returned
    }

    /// Answers which screens a fullscreen window let go of by it.
    fn rebuild_monitors(
        &mut self,
        infos: &[MonitorInfo],
        announce_from: Option<Focus>,
    ) -> Vec<usize> {
        // An empty enumeration is not the same as "there are no monitors": a mode
        // switch, a driver restart or a disconnected session can make every handle
        // fail to read, and the platform reports that as Ok(vec![]). Rebuilding on
        // it would drain the ring with nothing to rehome onto, so every managed
        // window would leave the model while still cloaked or hidden. Keep what we
        // have and wait for the next event.
        if infos.is_empty() {
            tracing::warn!("ignoring an empty monitor enumeration");
            return Vec::new();
        }

        let origins = lost::match_screens(self.core.monitors().elements(), &self.lost, infos);
        let focused_before = self.core.focused_indices().ok().map(|(monitor, _)| monitor);
        let focused_window = self.core.focused_window_id();
        let mut focused_after = origins
            .iter()
            .position(|origin| matches!(origin, Origin::Ring(idx) if Some(*idx) == focused_before));

        let mut previous = Vec::new();
        while let Some(monitor) = self.core.remove_monitor(0) {
            previous.push(Some(monitor));
        }

        // How many workspaces the screens that are staying have, so a new one
        // is never the odd screen out with a single empty workspace.
        let usual_workspaces = previous
            .iter()
            .flatten()
            .map(|monitor| monitor.workspaces().len())
            .max()
            .unwrap_or(1)
            .max(1);

        let mut returned = self.take_back(&origins, &mut previous);
        let brought = !returned.is_empty();
        let mut keys = HashMap::new();
        let mut fresh = Vec::new();
        for (idx, (info, origin)) in infos.iter().zip(&origins).enumerate() {
            let known = match origin {
                Origin::Ring(at) => previous.get_mut(*at).and_then(Option::take),
                Origin::Lost(at) => returned.remove(at).map(|lost| {
                    keys.insert(lost.key, idx);
                    if lost.stale {
                        fresh.push(idx);
                    }
                    lost.screen
                }),
                Origin::New => None,
            };
            let mut monitor = known.unwrap_or_else(|| {
                fresh.push(idx);
                Monitor::new(info.id.0, info.size, info.work_area)
            });
            apply_monitor_info(&mut monitor, info);
            self.core.add_monitor(monitor);
        }

        // A display that has just been attached has never been configured. Only
        // that one: shaping every monitor here would put the workspaces of the
        // screens that never moved back to their configured layout and padding,
        // throwing away whatever a command had set on them.
        for idx in fresh {
            let config = self.visual_config.clone();
            if !config.apply_to_monitor(&mut self.core, idx) {
                // No entry configures it, so match the screens it joined
                // rather than coming up with one workspace.
                if let Some(monitor) = self.core.monitors_mut().get_mut(idx) {
                    monitor.ensure_workspaces(usual_workspaces);
                }
            }
        }

        // Whatever was left behind on a monitor that is gone, remembered as it
        // was and then moved to one that is here.
        //
        // Taken workspace by workspace, not window by window. Flattening the
        // vanished monitor through `all_windows` and re-adding each window
        // destroyed everything about how they were arranged: a stack of three
        // became three containers, a window floated by hand came back tiled
        // because no rule said to float it, and with `Append` behaviour the
        // whole screen collapsed into one stack. `Workspace::absorb` keeps the
        // containers, the stacks, the floating list and the modes, which is
        // what the model's own reconcile path has always done.
        let mut gone_keys = HashMap::new();
        let mut vanished = Vec::new();
        for (at, monitor) in previous.into_iter().enumerate() {
            let Some(monitor) = monitor else { continue };
            self.lost_key += 1;
            gone_keys.insert(at, self.lost_key);
            vanished.push(monitor);
        }
        let ways = self.lost.iter_mut().map(|lost| &mut lost.onto);
        let ways = ways.chain(self.homeward.values_mut().map(|(home, _)| home));
        for way in ways {
            *way = match *way {
                Onto::Ring(at) => origins
                    .iter()
                    .position(|origin| *origin == Origin::Ring(at))
                    .map(Onto::Ring)
                    .or_else(|| gone_keys.get(&at).map(|key| Onto::Lost(*key)))
                    .unwrap_or(Onto::Ring(0)),
                Onto::Lost(key) => keys
                    .get(&key)
                    .map_or(Onto::Lost(key), |idx| Onto::Ring(*idx)),
            };
        }
        let mut new_keys: Vec<u64> = gone_keys.into_values().collect();
        new_keys.sort_unstable();
        for (key, monitor) in new_keys.into_iter().zip(&vanished) {
            self.lost.push(LostScreen {
                key,
                screen: monitor.clone(),
                onto: Onto::Ring(0),
                stale: false,
            });
        }
        while self.lost.len() > lost::MAX_LOST {
            lost::forget_oldest(&mut self.lost);
        }
        let carried: usize = vanished
            .iter()
            .flat_map(|monitor| monitor.workspaces().iter())
            .map(|workspace| workspace.all_windows().count())
            .sum();
        if carried > 0 {
            tracing::warn!(
                count = carried,
                "rehoming windows from a monitor that went away"
            );
        }
        for mut gone in vanished {
            for (idx, workspace) in std::mem::take(gone.workspaces_mut())
                .into_vec()
                .into_iter()
                .enumerate()
            {
                let Some(survivor) = self.core.monitors_mut().get_mut(0) else {
                    continue;
                };
                survivor.ensure_workspaces(idx + 1);
                if let Some(target) = survivor.workspaces_mut().get_mut(idx) {
                    target.absorb(workspace);
                }
            }
        }

        // The window in use may be one that went home. The focus goes with it,
        // or the next command acts on a window the user is not in.
        if let Some(id) = focused_window
            && let Some((monitor, workspace)) = self.core.locate_window(id)
            && matches!(origins.get(monitor), Some(Origin::Lost(_)))
            && let Some(screen) = self.core.monitors_mut().get_mut(monitor)
        {
            screen.workspaces_mut().focus(workspace);
            if let Some(workspace) = screen.workspaces_mut().get_mut(workspace) {
                workspace.focus_window(id);
            }
            focused_after = Some(monitor);
        }

        // Then make the screen agree about what is off it. The retile that
        // follows a display change only ever shows a window, so without this
        // everything that arrived on a workspace nobody is looking at stayed
        // on screen, untiled, over the surviving monitor's layout, while the
        // model recorded it as hidden. A screen that came back is the same.
        if carried > 0 || brought {
            let visible: std::collections::BTreeSet<_> =
                self.core.visible_window_ids().into_iter().collect();
            let mut settling = Changes::none();
            for id in self.core.all_window_ids() {
                if !visible.contains(&id) {
                    settling.hide.push(id);
                }
            }
            settling.settle();
            self.apply_changes(settling);
        }

        if let Some(idx) = focused_after {
            self.core.monitors_mut().focus(idx);
        }

        // Before the recheck, which announces what it moves itself.
        if let Some(before) = announce_from {
            self.announce(before);
        }
        // The indices the fullscreen windows were held by belong to the ring
        // that is gone, so each is asked again against the new one.
        let let_go = self.recheck_fullscreen("the displays changed");
        self.reroute_after_display_change();

        tracing::info!(
            monitors = self.core.monitors().len(),
            "monitor ring rebuilt"
        );
        let_go
    }

    fn on_mouse_focus(&mut self, hwnd: Hwnd) {
        if self.core.focus_follows_mouse.is_none() || self.core.is_paused {
            return;
        }
        if self.foreground == Some(hwnd) || !self.core.is_managed(window_id(hwnd)) {
            return;
        }
        tracing::debug!(%hwnd, "focus follows mouse");
        // The user moved the mouse there, with a setting they turned on.
        let was = std::mem::replace(&mut self.asked_by_user, true);
        self.focus_hwnd(hwnd);
        self.asked_by_user = was;
    }

    // -----------------------------------------------------------------
    // commands
    // -----------------------------------------------------------------

    /// Runs one operation on the model and applies whatever it changed.
    ///
    /// Refused while paused. `apply_changes` touches no window in that state,
    /// so the model would drift away from the desktop and every command,
    /// `mochic close` included, would answer `Ok` for something that did not
    /// happen.
    fn run_op(
        &mut self,
        op: impl FnOnce(&mut CoreState) -> mochi_core::Result<Changes>,
    ) -> Response {
        if self.core.is_paused {
            return Response::error(PAUSED);
        }
        self.run_op_even_when_paused(op)
    }

    /// The same without the pause check, for the command that lifts it.
    fn run_op_even_when_paused(
        &mut self,
        op: impl FnOnce(&mut CoreState) -> mochi_core::Result<Changes>,
    ) -> Response {
        let before = self.focus();
        match op(&mut self.core) {
            Ok(changes) => {
                self.apply_changes(changes);
                self.announce(before);
                Response::Ok
            }
            Err(e) => Response::error(e),
        }
    }

    /// The same, followed by a `layout-change` notification.
    fn run_layout_op(
        &mut self,
        op: impl FnOnce(&mut CoreState) -> mochi_core::Result<Changes>,
    ) -> Response {
        // `announce` compares the arrangement of every workspace, so a command
        // that asks for the layout a workspace already has tells nobody. The
        // flip is part of it: mirroring a layout keeps its name and is still a
        // different arrangement, so a bar that redraws on this has to hear it.
        self.run_op(op)
    }

    /// Runs a command the user gave, from a bound key or from `mochic`.
    fn handle_command(&mut self, command: Command) -> (Response, Flow) {
        let was = std::mem::replace(&mut self.asked_by_user, true);
        let out = self.run_command(command);
        self.asked_by_user = was;
        out
    }

    fn run_command(&mut self, command: Command) -> (Response, Flow) {
        use mochi_client as wire;

        if self.core.unmanaged_window_operation_behaviour
            == mochi_core::model::OperationBehaviour::NoOp
            && acts_on_the_focused_window(&command)
            && !self.foreground_is_managed()
        {
            return (
                Response::error("the focused window is not managed"),
                Flow::Continue,
            );
        }

        let response = match command {
            Command::State => {
                // Refreshed here, not only when a subscribe command arrives.
                // The fan-out thread drops a subscriber whose pipe has died,
                // and the copy this document reports never heard about it, so
                // `mochic state` listed bars that were gone for good.
                self.session.subscribers = self.subscribers.names().to_vec();
                let mut state = snapshot(
                    &self.session,
                    &self.core,
                    self.foreground,
                    &self.on_screen(),
                );
                if let Some(object) = state.as_object_mut() {
                    object.insert("fullscreen".into(), self.fullscreen_json());
                }
                Response::State { state }
            }
            Command::Query { target } => self.query(target),
            Command::Why => self.explain_foreground(),
            Command::Doctor => self.diagnose(),
            Command::Stop => {
                tracing::info!("stop requested");
                return (Response::Ok, Flow::Stop);
            }
            Command::Start => Response::Ok,
            Command::Quickstart => self.quickstart(),

            // --- lifecycle ---------------------------------------------
            Command::TogglePause => {
                let response = self.run_op_even_when_paused(CoreState::toggle_pause);
                tracing::info!(paused = self.core.is_paused, "pause toggled");
                if self.core.is_paused {
                    self.clear_visuals();
                } else {
                    // Look at the desktop again before tiling it. While paused
                    // the model only ever shrinks: a destroyed, minimized or
                    // cloaked window still leaves it, because a window that is
                    // gone must never stay in the model, but a window that
                    // appears is dropped on the floor. So anything opened
                    // during the pause, and anything that was minimized and
                    // restored across it, was never managed again and sat
                    // untiled over the layout for the rest of the session.
                    self.adopt_newly_eligible();
                    self.settle_tiles();
                    // A display change during the pause rehomes windows onto
                    // workspaces nobody is looking at, and the hide it sends
                    // is dropped while paused. The retile only ever shows.
                    if std::mem::take(&mut self.scratchpads_owed) {
                        self.hide_idle_scratchpads();
                    }
                    self.hide_what_the_model_hides();
                    self.refile_after_pause();
                    self.follow_front();
                    self.put_away_again();
                    self.retile();
                }
                self.notify(NotificationEvent::Pause {
                    paused: self.core.is_paused,
                });
                response
            }
            Command::ReloadConfiguration => match self.reload_config() {
                Ok(()) => Response::Ok,
                Err(e) => Response::error(format!("{e:#}")),
            },
            Command::Retile => {
                self.refresh_min_sizes();
                self.run_op(CoreState::retile)
            }
            Command::RestoreWindows => self.restore_stranded_windows(),

            // --- focus and movement ------------------------------------
            Command::Focus { direction } => {
                self.run_op(|core| core.focus_direction(direction_of(direction)))
            }
            Command::CycleFocus { direction } => {
                self.run_op(|core| core.cycle_focus(cycle_of(direction)))
            }
            Command::Move { direction } => {
                self.run_op(|core| core.move_direction(direction_of(direction)))
            }
            Command::CycleMove { direction } => {
                self.run_op(|core| core.cycle_move(cycle_of(direction)))
            }
            Command::ResizeAxis { axis, sizing } => {
                self.run_op(|core| core.resize_axis(axis_of(axis), sizing_of(sizing)))
            }
            Command::ResizeEdge { direction, sizing } => {
                self.run_op(|core| core.resize_edge(direction_of(direction), sizing_of(sizing)))
            }
            Command::Promote => self.run_op(CoreState::promote),
            Command::PromoteFocus => self.run_op(CoreState::promote_focus),

            // --- window state ------------------------------------------
            Command::ToggleFloat => {
                let toggled = self.core.focused_window_id();
                let response = self.run_op(CoreState::toggle_float);
                // A game the user tiled by hand stays tiled after a minimize.
                if let Some(id) = toggled
                    && !self.is_floating(id)
                {
                    self.floats_for_life.remove(&handle(id));
                }
                response
            }
            Command::ToggleFloatOverride => {
                // Not an operation on the model's geometry: nothing already on
                // screen moves, the next window to appear is the one that
                // notices. `add_window` reads the flag.
                self.core.float_override = !self.core.float_override;
                tracing::info!(
                    float_override = self.core.float_override,
                    "float override toggled"
                );
                Response::Ok
            }
            Command::ToggleMaximize => self.run_op(CoreState::toggle_maximize),
            Command::ToggleMonocle => self.run_op(CoreState::toggle_monocle),
            Command::Minimize => {
                if let Some(id) = self.core.focused_window_id()
                    && !self.core.is_paused
                {
                    self.forget_way_home(id);
                }
                self.run_op(CoreState::minimize_focused_window)
            }
            Command::Close => self.run_op(CoreState::close_focused_window),
            Command::Manage => self.manage_foreground(),
            Command::Unmanage => self.unmanage_foreground(),

            // --- stacks -------------------------------------------------
            Command::Stack { direction } => self.run_op(|core| core.stack(direction_of(direction))),
            Command::Unstack => self.run_op(CoreState::unstack),
            Command::StackAll => self.run_op(CoreState::stack_all),
            Command::FocusStackWindow { index } => {
                self.run_op(|core| core.focus_stack_window(index))
            }
            Command::UnstackAll => self.run_op(CoreState::unstack_all),
            Command::CycleStack { direction } => {
                self.run_op(|core| core.cycle_stack(cycle_of(direction)))
            }

            // --- layouts -------------------------------------------------
            Command::CycleLayout { direction } => {
                self.run_layout_op(|core| core.cycle_layout(cycle_of(direction)))
            }
            Command::ChangeLayout { layout } => {
                self.run_layout_op(|core| core.change_layout(layout_of(layout)))
            }
            Command::FlipLayout { axis } => {
                self.run_layout_op(|core| core.flip_layout(axis_of(axis)))
            }
            // Not a layout change: the workspace keeps the layout it had, it
            // just stops being arranged by it, so no `layout-change` goes out.
            Command::ToggleTiling => self.run_op(CoreState::toggle_tiling),

            // --- workspaces ----------------------------------------------
            Command::FocusWorkspace { index } => self.run_op(|core| core.focus_workspace(index)),
            Command::MoveToWorkspace { index } => {
                self.run_op(|core| core.move_to_workspace(index, true))
            }
            Command::SendToWorkspace { index } => {
                self.run_op(|core| core.move_to_workspace(index, false))
            }
            Command::CycleWorkspace { direction } => {
                self.run_op(|core| core.cycle_workspace(cycle_of(direction)))
            }
            Command::FocusLastWorkspace => self.run_op(CoreState::focus_last_workspace),
            Command::FocusNamedWorkspace { name } => {
                self.run_op(|core| core.focus_named_workspace(&name))
            }
            Command::MoveToNamedWorkspace { name } => {
                self.run_op(|core| core.move_to_named_workspace(&name, true))
            }
            Command::SendToNamedWorkspace { name } => {
                self.run_op(|core| core.move_to_named_workspace(&name, false))
            }
            Command::WorkspacePadding {
                monitor,
                workspace,
                size,
            } => self.set_padding(monitor, workspace, Some(size), None),
            Command::ContainerPadding {
                monitor,
                workspace,
                size,
            } => self.set_padding(monitor, workspace, None, Some(size)),

            // --- scratchpads -------------------------------------------
            Command::ToggleScratchpad { name } => self.toggle_scratchpad(&name),
            Command::ScratchpadClaim { name } => self.claim_scratchpad(&name),
            Command::ScratchpadRelease { name } => self.release_scratchpad(&name),

            // --- monitors -------------------------------------------------
            Command::FocusMonitor { index } => self.run_op(|core| core.focus_monitor(index)),
            Command::MoveToMonitor { index } => {
                self.run_op(|core| core.move_to_monitor(index, true))
            }
            Command::SendToMonitor { index } => {
                self.run_op(|core| core.move_to_monitor(index, false))
            }
            Command::CycleMonitor { direction } => {
                self.run_op(|core| core.cycle_monitor(cycle_of(direction)))
            }

            // --- input behaviour -------------------------------------------
            Command::FocusFollowsMouse { state } => {
                self.core.focus_follows_mouse = state
                    .is_enabled()
                    .then_some(mochi_core::model::FocusFollowsMouseImplementation::Mochi);
                if let Some(mouse) = &self.mouse {
                    mouse.set_enabled(state.is_enabled());
                }
                Response::Ok
            }
            Command::MouseFollowsFocus { state } => {
                self.core.mouse_follows_focus = state.is_enabled();
                Response::Ok
            }
            Command::WindowContainerBehaviour { behaviour } => {
                self.core.window_container_behaviour = container_behaviour_of(behaviour);
                Response::Ok
            }
            Command::ToggleWindowContainerBehaviour => {
                self.core.window_container_behaviour = match self.core.window_container_behaviour {
                    mochi_core::model::WindowContainerBehaviour::Create => {
                        mochi_core::model::WindowContainerBehaviour::Append
                    }
                    mochi_core::model::WindowContainerBehaviour::Append => {
                        mochi_core::model::WindowContainerBehaviour::Create
                    }
                };
                Response::Ok
            }
            Command::CrossMonitorMoveBehaviour { behaviour } => {
                self.core.cross_monitor_move_behaviour = move_behaviour_of(behaviour);
                Response::Ok
            }
            Command::WindowHidingBehaviour { behaviour } => {
                // Windows already off screen keep the method they were hidden
                // with: the record stores it per window, and restoring one with
                // the wrong call would leave it invisible for good.
                self.core.window_hiding_behaviour = hiding_behaviour_of(behaviour);
                Response::Ok
            }
            Command::UnmanagedWindowOperationBehaviour { behaviour } => {
                self.core.unmanaged_window_operation_behaviour = operation_behaviour_of(behaviour);
                Response::Ok
            }

            // --- rules ------------------------------------------------------
            Command::FloatRule {
                identifier,
                id,
                matching_strategy,
            } => self.add_rule(identifier, id, matching_strategy, RuleDecision::Float),
            Command::IgnoreRule {
                identifier,
                id,
                matching_strategy,
            } => self.add_rule(identifier, id, matching_strategy, RuleDecision::Ignore),
            Command::ManageRule {
                identifier,
                id,
                matching_strategy,
            } => self.add_rule(identifier, id, matching_strategy, RuleDecision::Tile),
            Command::WorkspaceRule {
                identifier,
                id,
                monitor,
                workspace,
                initial_only,
                matching_strategy,
            } => self.add_workspace_rule(
                identifier,
                id,
                matching_strategy,
                monitor,
                workspace,
                initial_only,
            ),

            // --- subscriptions -----------------------------------------------
            Command::SubscribePipe { name } => match self.subscribers.add(&name) {
                Ok(()) => {
                    self.session.subscribers = self.subscribers.names().to_vec();
                    Response::Ok
                }
                Err(e) => Response::error(e),
            },
            Command::UnsubscribePipe { name } => match self.subscribers.remove(&name) {
                Ok(()) => {
                    self.session.subscribers = self.subscribers.names().to_vec();
                    Response::Ok
                }
                Err(e) => Response::error(e),
            },

            // --- visuals -----------------------------------------------
            Command::ToggleTransparency => {
                let on = !self.session.settings.transparency;
                self.visual_config.transparency = Some(on);
                self.apply_visuals("transparency")
            }
            Command::Border { state } => {
                self.visual_config.border = Some(state.is_enabled());
                self.apply_visuals("border")
            }
            Command::BorderWidth { width } => {
                self.visual_config.border_width = Some(width);
                self.apply_visuals("border-width")
            }
            Command::BorderOffset { offset } => {
                self.visual_config.border_offset = Some(offset);
                self.apply_visuals("border-offset")
            }
            Command::BorderStyle { style } => {
                self.visual_config.border_style = Some(border_style_of(style));
                self.apply_visuals("border-style")
            }
            Command::BorderColour { kind, r, g, b } => {
                let colour = Colour::new(r, g, b);
                let colours = self.visual_config.border_colours.get_or_insert_default();
                match kind {
                    wire::WindowKind::Single => colours.single = Some(colour),
                    wire::WindowKind::Stack => colours.stack = Some(colour),
                    wire::WindowKind::Monocle => colours.monocle = Some(colour),
                    wire::WindowKind::Floating => colours.floating = Some(colour),
                    wire::WindowKind::Unfocused => colours.unfocused = Some(colour),
                }
                self.apply_visuals("border-colour")
            }
            Command::Animation { state } => {
                self.animation_settings().enabled = Some(state.is_enabled());
                self.apply_visuals("animation")
            }
            Command::AnimationDuration { duration } => {
                self.animation_settings().duration = Some(duration);
                self.apply_visuals("animation-duration")
            }
            Command::AnimationFps { fps } => {
                self.animation_settings().fps = Some(fps);
                self.apply_visuals("animation-fps")
            }
            Command::AnimationStyle { style } => {
                self.animation_settings().style = Some(animation_style_of(style));
                // The wire spelling is what `mochic state` prints, and the file
                // only carries the curves it names itself.
                self.session.settings.animation_style = style;
                self.apply_visuals("animation-style")
            }

            // --- hotkeys -----------------------------------------------
            Command::Hotkeys => Response::Hotkeys {
                hotkeys: self.hotkey_document(),
            },
            Command::SetHotkeys { state } => self.set_hotkeys(boolean(state)),
            Command::ToggleGameMode => self.toggle_game_mode(),
        };

        (response, Flow::Continue)
    }

    /// What `mochic hotkeys` prints: the file, the gate, the bindings and the
    /// lines that did not parse.
    fn hotkey_document(&self) -> serde_json::Value {
        let bindings: Vec<_> = self
            .hotkey_rows
            .iter()
            .map(|row| match &row.mode {
                Some(mode) => {
                    serde_json::json!({ "mode": mode, "keys": row.keys, "command": row.command })
                }
                None => serde_json::json!({ "keys": row.keys, "command": row.command }),
            })
            .collect();
        // Composed here rather than stored, so a reload that rewrites the parse errors keeps it.
        let mut errors = Vec::with_capacity(self.hotkey_errors.len() + 1);
        if self.hotkeys.is_none() && self.no_hook == NoHook::Failed {
            errors.push(NoHook::Failed.reason().to_owned());
        }
        errors.extend(self.hotkey_errors.iter().cloned());
        serde_json::json!({
            "path": self.hotkey_path.as_ref().map(|p| p.display().to_string()),
            "gate": self.hotkeys.as_ref().map_or("off", |h| h.gate().as_str()),
            "hook": self.hotkeys.as_ref().map_or(self.no_hook.as_str(), |_| "installed"),
            "bindings": bindings,
            "errors": errors,
        })
    }

    /// Leaves game mode, putting back the pause it found.
    ///
    /// Shared, because there are two ways out that are not the toggle itself
    /// and both have to consume the remembered pause: asking for the keyboard
    /// with `set-hotkeys`, and a reload that leaves no binding able to toggle.
    /// A leave that forgets the memory arms it for the next press, which is
    /// then read as ENTERING and records game mode's own pause as the user's.
    ///
    /// The gate is left to the caller, which knows what it wants to put there.
    fn leave_game_mode(&mut self, why: &str) -> Response {
        let (_, was_paused) = self.before_game_mode.take().unwrap_or((Gate::All, false));
        tracing::info!(game_mode = false, why, "leaving game mode");
        if self.core.is_paused != was_paused {
            // Not `handle_command`: a reloaded file leaves game mode too, and
            // that is not the user moving the focus.
            let (response, _) = self.run_command(Command::TogglePause);
            if !response.is_ok() {
                return response;
            }
        }
        Response::Ok
    }

    /// `set-hotkeys`: bind keys, or stop binding them without stopping tiling.
    fn set_hotkeys(&mut self, enable: bool) -> Response {
        let Some(gate) = self.hotkeys.as_ref().map(HotkeyDaemon::gate) else {
            return Response::error(self.no_hook.reason());
        };

        // Asking for the keyboard while game mode holds it is a request to
        // LEAVE game mode, not a way to end up half in it. Leaving here is what
        // consumes the remembered pause.
        //
        // Without this the memory stays armed and still says `All`, so the next
        // press of the game-mode key is read as ENTERING and overwrites it with
        // the pause game mode itself set. From then on every round trip
        // restores `paused = true`, and the toggle can never unpause again:
        // the keyboard comes back, the desktop stays untiled, and `mochic
        // state` reports `paused: true` with nothing to say why.
        if gate == Gate::GameMode {
            let response = self.leave_game_mode("the keyboard was asked for");
            if !response.is_ok() {
                return response;
            }
        }

        if let Some(hotkeys) = self.hotkeys.as_mut() {
            hotkeys.set_gate(if enable { Gate::All } else { Gate::Off });
        }
        Response::Ok
    }

    /// `toggle-game-mode`: the game in front gets every key but this one, and
    /// tiling stops until it is pressed again.
    ///
    /// The gate is the whole state. Nothing is written down and nothing is
    /// restarted, so a daemon that is killed in game mode comes back normal
    /// rather than in a half-suspended state nobody can leave.
    fn toggle_game_mode(&mut self) -> Response {
        let Some(hotkeys) = self.hotkeys.as_ref() else {
            return Response::error(self.no_hook.reason());
        };
        let entering = hotkeys.gate() != Gate::GameMode;

        // What to put back, remembered rather than assumed. Leaving used to
        // set the gate to `All` and derive the pause from "we must be leaving",
        // so it handed back a keyboard the user had switched off with
        // `set-hotkeys disable` and resumed tiling they had paused themselves.
        // Neither was game mode's to give back.
        let (gate, paused) = if entering {
            let remembered = (hotkeys.gate(), self.core.is_paused);
            self.before_game_mode = Some(remembered);
            (Gate::GameMode, true)
        } else {
            self.before_game_mode.take().unwrap_or((Gate::All, false))
        };

        if let Some(hotkeys) = self.hotkeys.as_mut() {
            hotkeys.set_gate(gate);
        }

        // Tiling follows the keys. Going through the command keeps the pause
        // notification, the visuals and the model in step with `toggle-pause`.
        if self.core.is_paused != paused {
            let (response, _) = self.run_command(Command::TogglePause);
            if !response.is_ok() {
                return response;
            }
        }
        tracing::info!(game_mode = entering, "game mode");
        Response::Ok
    }

    /// `doctor`: check the daemon's picture of the desktop against the real one.
    ///
    /// The test suite cannot do this. It drives a fake desktop that only ever
    /// changes when Mochi changes it, so every test passes while the model and
    /// the screen disagree. A real desktop moves on its own: applications cloak
    /// their own windows, a virtual desktop takes one away, Windows refuses a
    /// call because the window outranks us, a handle is reused. Every defect
    /// found on this project by looking at a screen rather than at a test was
    /// one of these, so this asks the questions a test cannot.
    ///
    /// Each finding names a window and says what is wrong in the terms the
    /// user would see it: a tile reserved for a window that is not there is a
    /// hole on their screen.
    fn diagnose(&self) -> Response {
        let mut findings: Vec<serde_json::Value> = Vec::new();
        let mut note = |kind: &str, hwnd: Hwnd, detail: String| {
            let (title, exe) = self
                .core
                .window(window_id(hwnd))
                .map(|w| (w.title.clone(), w.exe.clone()))
                .unwrap_or_default();
            findings.push(serde_json::json!({
                "kind": kind,
                "hwnd": hwnd.to_string(),
                "title": title,
                "exe": exe,
                "detail": detail,
            }));
        };

        for id in self.core.all_window_ids().collect::<Vec<_>>() {
            let hwnd = handle(id);
            let hidden_by_us = self.we_hid(hwnd);
            match self.platform.window_info(hwnd) {
                Err(_) => note(
                    "gone",
                    hwnd,
                    "the window no longer exists, and Mochi still has it".into(),
                ),
                Ok(info) => {
                    if !info.reachable {
                        note(
                            "unreachable",
                            hwnd,
                            "Windows will not let Mochi move this window, so its tile can never be filled".into(),
                        );
                    }
                    if !hidden_by_us
                        && !self.minimized.contains(&hwnd)
                        && !self.platform.is_on_screen(hwnd)
                    {
                        note(
                            "hole",
                            hwnd,
                            "the window is off screen but still holds a tile, so the layout has a hole in it".into(),
                        );
                    }
                }
            }
        }

        // The other direction: the record of what Mochi took off screen is what
        // `mochic stop` and the next start work from. An entry that is wrong
        // costs a pointless call; one that is missing is a window the user
        // cannot get back without another window manager.
        for hwnd in record(&self.hidden).handles() {
            match self.platform.window_info(hwnd) {
                Err(_) => note(
                    "stale-record",
                    hwnd,
                    "Mochi has this written down as hidden, but the window is gone".into(),
                ),
                Ok(_) if self.platform.is_on_screen(hwnd) => note(
                    "wrong-record",
                    hwnd,
                    "Mochi has this written down as hidden, and it is on screen".into(),
                ),
                // The worst state the record can reach, and the one it cannot
                // see for itself: Mochi took the window off screen while it
                // had the rights to, and no longer has them. Every restore
                // from here fails, so `mochic stop` cannot keep its promise
                // and neither can the next start. It happens when Mochi is
                // restarted with fewer rights than it had, which is exactly
                // what starting it once from an administrator terminal and
                // once normally does.
                Ok(_) if self.platform.outranks_us(hwnd) => note(
                    "cannot-restore",
                    hwnd,
                    "Mochi took this window off screen and can no longer put it back, because the window now outranks it: every restore is refused. Bring it back yourself from the taskbar or with alt+tab".into(),
                ),
                Ok(_) => {}
            }
        }

        // Nothing above this is about the keyboard, and this is the finding
        // that cost the most to work out by hand. A low-level keyboard hook in
        // a normal process is given no key presses at all while a window that
        // outranks it holds the focus, so every binding stops working inside
        // that one window and there is nothing on screen, and nothing in the
        // log, to say so. It reads exactly like the hotkeys being broken.
        for info in self.platform.windows().unwrap_or_default() {
            if info.visible && !info.title.is_empty() && self.platform.outranks_us(info.hwnd) {
                findings.push(serde_json::json!({
                    "kind": "hotkeys-blocked",
                    "hwnd": info.hwnd.to_string(),
                    "title": info.title,
                    "exe": info.exe,
                    "detail": "this window runs as administrator and Mochi does not, so Windows gives Mochi no key presses at all while it has the focus: every Mochi hotkey is dead in this window".to_owned(),
                }));
            }
        }

        // The file asks for rights this process does not have: it was started
        // directly, or the prompt was declined, or the key was turned on while
        // it ran. Nothing here can change that, and nothing else says so.
        if self.session.elevated_configured && !self.session.elevated {
            findings.push(serde_json::json!({
                "kind": "not-elevated",
                "hwnd": "",
                "title": "",
                "exe": "",
                "detail": "mochi.json asks for Mochi to run as administrator and this daemon runs with normal rights, so windows of programs running as administrator stay out of reach and their key presses are withheld: stop it and start it again with mochic start, and accept the prompt".to_owned(),
            }));
        }

        if let Some(problem) = &self.app_rules_problem {
            findings.push(serde_json::json!({
                "kind": "app-rules",
                "hwnd": "",
                "title": "",
                "exe": "",
                "detail": format!("{problem}: fix the file and run mochic reload-configuration"),
            }));
        }

        for problem in self
            .scratchpads
            .iter()
            .filter_map(Scratchpad::brought_no_window)
        {
            findings.push(serde_json::json!({
                "kind": "scratchpad-no-window",
                "hwnd": "",
                "title": "",
                "exe": "",
                "detail": format!("{problem}: check command and match in mochi.json"),
            }));
        }

        Response::Doctor {
            doctor: serde_json::json!({
                "managed": self.core.all_window_ids().count(),
                "off_screen": record(&self.hidden).handles().len(),
                "elevated": self.session.elevated,
                "findings": findings,
            }),
        }
    }

    /// `why`: explain what Mochi makes of the window in front.
    ///
    /// Mochi already decides this for every window, and already writes the
    /// answer down -- in the log file, which is the one place someone who is
    /// not already debugging Mochi will never look. This asks the same
    /// question on purpose and answers it in words, so that "why is this
    /// window not tiling" stops being a question only the author can answer.
    fn explain_foreground(&self) -> Response {
        let Some(hwnd) = self
            .foreground
            .or_else(|| self.platform.foreground_window())
        else {
            return Response::error("no window is focused");
        };
        let info = match self.platform.window_info(hwnd) {
            Ok(info) => info,
            Err(e) => return Response::error(e),
        };
        let mut why = serde_json::json!({
            "hwnd": info.hwnd.to_string(),
            "title": info.title,
            "exe": info.exe,
            "class": info.class,
        });
        let object = why.as_object_mut().expect("json! was given an object");

        // Said for a managed window as much as an unmanaged one: the keyboard
        // is a separate question from the tiling, and a window can be tiled
        // perfectly while none of the keys work in it.
        if self.platform.outranks_us(hwnd) {
            object.insert("hotkeys_blocked".into(), true.into());
        }

        if let Some((monitor, workspace)) = self.core.locate_window(window_id(hwnd)) {
            object.insert("managed".into(), true.into());
            object.insert("monitor".into(), monitor.into());
            object.insert("workspace".into(), workspace.into());
            if let Some(&held) = self.fullscreen.get(&hwnd) {
                object.insert("fullscreen_monitor".into(), held.into());
            }
            if self.is_floating(window_id(hwnd)) {
                object.insert("floating".into(), true.into());
            }
            // The names `state` already gives the pause and a workspace with tiling off.
            if self.core.is_paused {
                object.insert("paused".into(), true.into());
            }
            if !self.is_on_tiled_workspace(window_id(hwnd)) {
                object.insert("tile".into(), false.into());
            }
            return Response::Why { why };
        }
        object.insert("managed".into(), false.into());

        // Asked in the order the daemon itself asks, so the reason given is
        // the one that actually decided this window's fate and not merely the
        // first that happens to be true of it. A scratchpad comes first: it is
        // held out of the model before the pause or any rule is consulted.
        if let Some(index) = self.scratchpad_holding(hwnd) {
            object.insert("reason".into(), "scratchpad".into());
            object.insert(
                "scratchpad".into(),
                self.scratchpads[index].config.name.clone().into(),
            );
            return Response::Why { why };
        }
        if self.core.is_paused {
            object.insert("reason".into(), "paused".into());
            return Response::Why { why };
        }
        if !self.manage_classes.is_empty() && !self.class_is_forced(&info.class) {
            object.insert("reason".into(), "manage-class".into());
            return Response::Why { why };
        }
        let verdict = is_manageable_with(&info, false);
        let rescued = matches!(verdict, Err(reason)
            if reason.is_overridable() && self.core.rules.should_manage(&rule_info(&info)));
        match verdict {
            Err(reason) if !rescued => {
                object.insert("reason".into(), reason.as_str().into());
                object.insert("overridable".into(), reason.is_overridable().into());
            }
            _ if self.rules_say_ignore(&info) => {
                object.insert("reason".into(), "rule".into());
                // The user's own ignore is final, a community one yields to a
                // manage rule; `mochic why` advises differently for the two.
                let own = mochi_core::rules::matches_any(
                    &self.core.rules.own_ignore_rules,
                    &rule_info(&info),
                );
                object.insert("own".into(), own.into());
            }
            // Manageable, not ignored and still not in the model: it has only
            // just appeared, or a previous attempt to take it failed.
            _ => {
                object.insert("reason".into(), "unknown".into());
            }
        }
        Response::Why { why }
    }

    /// `manage`: take the foreground window past every heuristic a manage rule could overrule.
    fn manage_foreground(&mut self) -> Response {
        // With nothing else to focus, the last window stays noted when it is
        // minimized. A tile for it would stay empty.
        let is_up = |hwnd: &Hwnd| !self.platform.is_minimized(*hwnd);
        let Some(hwnd) = self
            .foreground
            .filter(is_up)
            .or_else(|| self.platform.foreground_window().filter(is_up))
        else {
            return Response::error("no window is focused");
        };
        if self.core.is_managed(window_id(hwnd)) {
            return Response::Ok;
        }
        // Paused, the window would only be queued and land on the focused workspace at unpause.
        if self.core.is_paused {
            return Response::error(PAUSED);
        }
        // Tiled, it would leave a hole in the layout each time the scratchpad hides it.
        if let Some(index) = self.scratchpad_holding(hwnd) {
            return Response::error(format!(
                "the focused window belongs to the scratchpad {:?}",
                self.scratchpads[index].config.name
            ));
        }
        let info = match self.platform.window_info(hwnd) {
            Ok(info) => info,
            Err(e) => return Response::error(e),
        };
        // `--manage-class` promises that nothing else on the desktop is touched.
        if !self.manage_classes.is_empty() && !self.class_is_forced(&info.class) {
            return Response::error(
                "this mochi was started with --manage-class and the focused window's class was not named",
            );
        }
        // Never a window nothing could tile: the taskbar, the desktop, an elevated one.
        if let Err(reason) = is_manageable_with(&info, true)
            && !reason.is_overridable()
        {
            return Response::error(format!("the focused window cannot be managed: {reason}"));
        }
        // The model would turn it away, so an ok here would be untrue.
        if self.rules_say_ignore(&info) {
            return Response::error("an ignore rule matches the focused window");
        }
        let window = core_window(&info).with_min_size(self.platform.min_size(hwnd));
        let (monitor, workspace) = self.destination(&info, &window);
        let before = self.focus();
        match self.core.add_window_to(monitor, workspace, window) {
            Ok(changes) => {
                self.routed.insert(hwnd);
                self.unmanaged_by_user.remove(&hwnd);
                self.notify(NotificationEvent::Manage {
                    window: window_ref(&info),
                });
                self.note_arrival(hwnd);
                self.apply_changes(changes);
                self.announce(before);
                Response::Ok
            }
            Err(e) => Response::error(e),
        }
    }

    /// `unmanage`: drop the foreground window and leave it where it is.
    fn unmanage_foreground(&mut self) -> Response {
        let Some(hwnd) = self
            .foreground
            .or_else(|| self.platform.foreground_window())
        else {
            return Response::error("no window is focused");
        };
        if !self.core.is_managed(window_id(hwnd)) {
            return Response::error("the focused window is not managed");
        }
        self.unmanage(hwnd, "unmanage command");
        self.unmanaged_by_user.insert(hwnd);
        Response::Ok
    }

    fn set_padding(
        &mut self,
        monitor: usize,
        workspace: usize,
        workspace_padding: Option<i32>,
        container_padding: Option<i32>,
    ) -> Response {
        // Refused before the write, or the new padding would show at unpause.
        if self.core.is_paused {
            return Response::error(PAUSED);
        }
        match self.core.workspace_mut(monitor, workspace) {
            Ok(target) => {
                if workspace_padding.is_some() {
                    target.workspace_padding = workspace_padding;
                }
                if container_padding.is_some() {
                    target.container_padding = container_padding;
                }
            }
            Err(e) => return Response::error(e),
        }
        self.run_op(CoreState::retile)
    }

    /// Puts one rule in the list its decision belongs to.
    ///
    /// The single place that knows the mapping, so adding a rule now and
    /// putting it back after a reload cannot drift apart.
    fn push_rule(&mut self, decision: RuleDecision, rule: MatchingRule) {
        match decision {
            RuleDecision::Ignore => {
                // Into both lists, exactly as the configuration file does it.
                // A rule the user types at their own keyboard carries the same
                // authority as one they wrote in their own file, so a manage
                // rule out of a community list cannot cancel it.
                self.core.rules.ignore_rules.push(rule.clone());
                self.core.rules.own_ignore_rules.push(rule);
            }
            RuleDecision::Float => self.core.rules.floating_applications.push(rule),
            RuleDecision::Tile => self.core.rules.manage_rules.push(rule),
        }
    }

    fn add_rule(
        &mut self,
        identifier: mochi_client::RuleIdentifier,
        id: String,
        strategy: mochi_client::MatchingStrategy,
        decision: RuleDecision,
    ) -> Response {
        let rule = MatchingRule::simple(identifier_of(identifier), id, strategy_of(strategy));
        if let Err(e) = rule.validate() {
            return Response::error(e);
        }
        // Every rule in `added_rules` is also in its list, so one check covers both.
        if !self
            .added_rules
            .iter()
            .any(|(d, r)| *d == decision && *r == rule)
        {
            self.push_rule(decision, rule.clone());
            self.added_rules.push((decision, rule));
        }
        // A rule that arrives after the window it describes has to catch up.
        self.reapply_rules();
        // And a manage rule is about windows that are not in the model at all,
        // which is the one case re-asking the model cannot reach.
        if decision == RuleDecision::Tile {
            self.adopt_newly_eligible();
            self.follow_front();
        }
        Response::Ok
    }

    /// Takes over every window on the desktop that the rules now allow and the
    /// model does not already hold.
    ///
    /// Only a `manage_rules` entry can turn a window Mochi was skipping into
    /// one it manages, so this is the other half of adding one: without it the
    /// rule would take effect on the application's *next* window and leave the
    /// one the user was looking at untiled.
    fn adopt_newly_eligible(&mut self) {
        let Ok(windows) = self.platform.windows() else {
            tracing::error!("could not enumerate the windows, adopting nothing");
            return;
        };
        let front = self
            .platform
            .foreground_window()
            .filter(|front| self.core.visible_window_ids().contains(&window_id(*front)));
        self.adopting = true;
        for info in windows {
            if self.core.window(window_id(info.hwnd)).is_some() {
                continue;
            }
            if !self.is_candidate(&info) || self.put_away_by_user(&info) {
                continue;
            }
            self.manage(&info);
        }
        self.adopting = false;
        // Before anything else is hidden, or it would be next.
        if let Some(front) = front
            && !self.core.visible_window_ids().contains(&window_id(front))
        {
            self.window_focused(front);
        }
    }

    /// Points the model back at the window that has the keyboard, after
    /// windows were taken in: the last of them is its focus. A hidden one only
    /// when it was reported in front. Windows can go on naming the one Mochi
    /// has just hidden.
    fn follow_front(&mut self) {
        if let Some(front) = self.platform.foreground_window()
            && self.core.is_managed(window_id(front))
            && (self.foreground == Some(front) || !self.we_hid(front))
        {
            self.window_focused(front);
        }
    }

    /// Adds a `workspace_rules` entry for the rest of this session.
    ///
    /// Not written to the configuration file, so it ends with the daemon. A
    /// reload keeps it: `load_config` puts `added_workspace_rules` back after
    /// the file's own list, the same way it keeps the rules above.
    fn add_workspace_rule(
        &mut self,
        identifier: mochi_client::RuleIdentifier,
        id: String,
        strategy: mochi_client::MatchingStrategy,
        monitor: usize,
        workspace: usize,
        initial_only: bool,
    ) -> Response {
        let rule = MatchingRule::simple(identifier_of(identifier), id, strategy_of(strategy));
        if let Err(e) = rule.validate() {
            return Response::error(e);
        }
        // A rule pointing at a screen that is not attached would silently send
        // windows nowhere, and the mistake would only show up as a window that
        // never opens where it was told to.
        if monitor >= self.core.monitors().len() {
            return Response::error(mochi_core::Error::MonitorNotFound(monitor));
        }
        // A workspace the configuration created counts, as for focus-workspace.
        if let Err(e) = self.core.check_workspace_idx_on(monitor, workspace) {
            return Response::error(e);
        }
        // Workspaces exist on demand everywhere else, and routing skips a rule
        // whose destination is not there yet. Without this the command would
        // be accepted, do nothing, and give no hint why.
        if let Some(monitor) = self.core.monitors_mut().get_mut(monitor) {
            monitor.ensure_workspaces(workspace + 1);
        }
        let entry = WorkspaceRule {
            monitor,
            workspace,
            rule,
            initial_only,
        };
        // Remembered so a reload puts it back, the same as the rules above,
        // with the screen it is for, which a display change can renumber.
        let (device, size) = self
            .core
            .monitors()
            .get(monitor)
            .map(|m| (m.device.clone(), m.size))
            .unwrap_or_default();
        self.added_workspace_rules.push(AddedRule {
            rule: entry.clone(),
            device,
            size,
        });
        self.workspace_rules.push(WorkspaceRule {
            monitor: entry.monitor,
            workspace: entry.workspace,
            rule: entry.rule.clone(),
            initial_only: entry.initial_only,
        });
        Response::Ok
    }

    /// Puts back every window that is off screen with nothing in the model to
    /// explain it.
    ///
    /// The escape hatch for the one failure that cannot be recovered from
    /// inside Windows: a window Mochi hid and then stopped tracking is
    /// invisible, out of Alt-Tab and unreachable, and no amount of clicking
    /// brings it back. A blunt "show everything" would work, but it would also
    /// drag every window on every hidden workspace onto the screen, so this
    /// compares the hiding record against the model and only touches the
    /// windows the model does not account for.
    fn restore_stranded_windows(&mut self) -> Response {
        let visible: std::collections::BTreeSet<_> =
            self.core.visible_window_ids().into_iter().collect();
        let accounted: std::collections::BTreeSet<Hwnd> = self
            .core
            .all_window_ids()
            .filter(|id| !visible.contains(id))
            .map(handle)
            .collect();

        let stranded: Vec<Hwnd> = {
            record(&self.hidden)
                .handles()
                .into_iter()
                .filter(|hwnd| !accounted.contains(hwnd))
                .collect()
        };

        if stranded.is_empty() {
            tracing::info!("no window is off screen without a reason");
            return Response::Ok;
        }

        self.ask(stranded.iter().copied());
        let (mut given_back, mut left_off) = (0, 0);
        for hwnd in stranded {
            // Read, not taken: an entry written again after a failure would
            // have lost who the window is.
            let behaviour = record(&self.hidden).behaviour_of(hwnd);
            let result = match behaviour {
                Some(behaviour) => {
                    crate::recover::undo_hiding(self.platform.as_ref(), hwnd, behaviour)
                }
                None => self.platform.set_cloaked(hwnd, false),
            };
            match result {
                Ok(()) => {
                    record(&self.hidden).show(hwnd);
                    given_back += 1;
                }
                Err(e) => {
                    // A window that was closed is not left off screen, it is gone.
                    if self.platform.window_info(hwnd).is_ok() {
                        left_off += 1;
                    }
                    // The entry stays. This is the last-resort escape hatch:
                    // clearing the record and then failing left the window
                    // cloaked and invisible to the very command the user would
                    // run again to rescue it.
                    // It can still be on its way, as in `show_window`.
                    self.returning.insert(hwnd);
                    tracing::error!(%hwnd, error = %e, "could not give a window back");
                }
            }
        }
        tracing::warn!(count = given_back, "gave stranded windows back");
        // The escape hatch must not claim a rescue that did not happen.
        match left_off {
            0 => Response::Ok,
            1 => Response::error("1 window could not be brought back"),
            n => Response::error(format!("{n} windows could not be brought back")),
        }
    }

    /// Re-asks the rules about every window that is already managed.
    fn reapply_rules(&mut self) {
        let windows: Vec<(WindowId, RuleDecision)> = self
            .core
            .monitors()
            .iter()
            .flat_map(|monitor| monitor.workspaces().iter())
            .flat_map(mochi_core::Workspace::all_windows)
            .map(|window| (window.id, self.core.rules.decide(&window.info())))
            .collect();

        for (id, decision) in windows {
            match decision {
                RuleDecision::Ignore => self.unmanage(handle(id), "a rule was added"),
                RuleDecision::Float if !self.core.is_tiled_by_hand(id) => {
                    let before = self.focus();
                    match self.core.float_window(id) {
                        Ok(changes) => {
                            self.apply_changes(changes);
                            self.announce(before);
                        }
                        Err(e) => tracing::debug!(%id, error = %e, "could not float"),
                    }
                }
                RuleDecision::Float | RuleDecision::Tile => {}
            }
        }
    }

    fn query(&self, target: QueryTarget) -> Response {
        let answer = match target {
            QueryTarget::MonitorCount => serde_json::json!(self.core.monitors().len()),
            QueryTarget::WindowCount => serde_json::json!(self.core.all_window_ids().count()),
            QueryTarget::Paused => serde_json::json!(self.core.is_paused),
            QueryTarget::DryRun => serde_json::json!(self.session.dry_run),
            QueryTarget::ConfigPath => {
                serde_json::json!(self.session.config_path().display().to_string())
            }
            QueryTarget::Version => serde_json::json!(self.session.version),
            QueryTarget::FocusedMonitorIndex => serde_json::json!(self.core.focused_monitor_idx()),
            QueryTarget::FocusedWorkspaceIndex => match self.core.focused_indices() {
                Ok((_, workspace)) => serde_json::json!(workspace),
                Err(e) => return Response::error(e),
            },
            QueryTarget::FocusedWorkspaceName => match self.core.focused_indices() {
                Ok((monitor, workspace)) => match self.core.monitors().get(monitor) {
                    Some(display) => serde_json::json!(display.workspace_name(workspace)),
                    None => return Response::error("no monitor is focused"),
                },
                Err(e) => return Response::error(e),
            },
            QueryTarget::FocusedContainerIndex => match self.core.focused_workspace() {
                Ok(workspace) => serde_json::json!(workspace.focused_container_idx()),
                Err(e) => return Response::error(e),
            },
            QueryTarget::FocusedWindowIndex => {
                match self
                    .core
                    .focused_container()
                    .map(|container| container.windows().focused_idx())
                {
                    Some(index) => serde_json::json!(index),
                    None => return Response::error("no window is focused"),
                }
            }
        };
        Response::Query { answer }
    }

    fn quickstart(&self) -> Response {
        let path = self.session.config_path();
        match config::write_default(path) {
            Ok(true) => {
                tracing::info!(path = %path.display(), "wrote a default configuration");
                Response::Ok
            }
            Ok(false) => Response::error(format!("{} already exists", path.display())),
            Err(e) => Response::error(e),
        }
    }

    /// The animation block of the live configuration, created on demand so a
    /// lone `mochic animation-fps` works against a file that never mentions
    /// animation.
    fn animation_settings(&mut self) -> &mut AnimationConfig {
        self.visual_config.animation.get_or_insert_default()
    }

    /// Hands the visual settings to the managers and redraws the workspace
    /// that is on screen.
    ///
    /// Every `mochic border`, `mochic transparency` and `mochic animation`
    /// call ends here. They used to write a field and leave the drawing to the
    /// next configuration reload, which made a new colour or duration look
    /// like it had been swallowed.
    fn apply_visuals(&mut self, what: &str) -> Response {
        self.session.settings.apply(&self.visual_config);
        self.ask(self.visuals.faded());
        self.visuals.set_settings(&self.visual_config);
        // Paused means Mochi has taken its visuals off the desktop on purpose.
        // The settings are kept and the retile that unpauses draws them.
        if !self.core.is_paused {
            self.draw();
        }
        tracing::info!(setting = what, "applied");
        Response::Ok
    }

    // -----------------------------------------------------------------
    // scratchpads
    // -----------------------------------------------------------------

    /// Replaces the scratchpad list with the one a configuration file names.
    ///
    /// An entry that keeps its name keeps its window, so a reload never
    /// starts a second copy of something already running. An entry the file
    /// no longer names gives its window back to the layout: dropping it on the
    /// floor while it was hidden would strand it off screen with nothing but
    /// the crash record left pointing at it.
    fn set_scratchpads(&mut self, entries: Vec<mochi_core::config::ScratchpadConfig>) {
        let mut previous = std::mem::take(&mut self.scratchpads);
        for config in entries {
            if let Err(e) = config.validate() {
                tracing::warn!(name = %config.name, error = %e, "a scratchpad was dropped");
                continue;
            }
            if self.scratchpad_named(&config.name).is_some() {
                tracing::warn!(name = %config.name, "a second scratchpad of the same name was dropped");
                continue;
            }
            let kept = previous
                .iter()
                .position(|pad| {
                    pad.config
                        .name
                        .trim()
                        .eq_ignore_ascii_case(config.name.trim())
                })
                .map(|index| previous.remove(index));
            // A run whose wait is over says nothing about a command or match that changed since.
            let launched = kept
                .as_ref()
                .filter(|pad| {
                    pad.is_waiting()
                        || (pad.config.command == config.command && pad.config.rule == config.rule)
                })
                .and_then(|pad| pad.launched);
            self.scratchpads.push(Scratchpad {
                config,
                hwnd: kept.as_ref().and_then(|pad| pad.hwnd),
                launched,
            });
        }
        for gone in previous {
            if let Some(hwnd) = gone.hwnd {
                tracing::info!(%hwnd, name = %gone.config.name, "the scratchpad is gone from the file, giving its window back");
                self.give_back(hwnd);
            }
        }
    }

    /// The scratchpad with this name, whatever its case.
    fn scratchpad_named(&self, name: &str) -> Option<usize> {
        self.scratchpads
            .iter()
            .position(|pad| pad.config.name.trim().eq_ignore_ascii_case(name.trim()))
    }

    /// The scratchpad holding this window, if one is.
    fn scratchpad_holding(&self, hwnd: Hwnd) -> Option<usize> {
        self.scratchpads
            .iter()
            .position(|pad| pad.hwnd == Some(hwnd))
    }

    /// The scratchpad of this name, or the answer that there is none.
    fn scratchpad_or_error(&self, name: &str) -> std::result::Result<usize, Response> {
        self.scratchpad_named(name).ok_or_else(|| {
            Response::error(format!(
                "no scratchpad is named {name:?}, the scratchpads list in mochi.json names them"
            ))
        })
    }

    /// Lets go of a handle whose window no longer exists.
    ///
    /// Windows reuses handle values, so a dead one kept here would sooner or
    /// later be some other window, summoned and hidden by a key that was never
    /// meant for it.
    fn forget_closed_scratchpad(&mut self, index: usize) {
        let Some(hwnd) = self.scratchpads[index].hwnd else {
            return;
        };
        if self.platform.window_info(hwnd).is_err() {
            tracing::info!(%hwnd, name = %self.scratchpads[index].config.name, "the scratchpad window is gone");
            self.scratchpads[index].hwnd = None;
            record(&self.hidden).show(hwnd);
            if self.foreground == Some(hwnd) {
                self.foreground = None;
            }
        }
    }

    /// A destroyed window that a scratchpad held is forgotten, so the next
    /// toggle starts the application again.
    fn scratchpad_window_closed(&mut self, hwnd: Hwnd) {
        if let Some(index) = self.scratchpad_holding(hwnd) {
            self.forget_closed_scratchpad(index);
        }
    }

    /// Whether Windows would refuse Mochi every move and every cloak.
    fn out_of_reach(&self, info: &WindowInfo) -> bool {
        !info.reachable || self.platform.outranks_us(info.hwnd)
    }

    /// Hands a window that appeared to the scratchpad whose command is
    /// waiting for it. True when it was taken.
    ///
    /// The first match only, and only while the command's window is open: a
    /// window that matches later is left to the layout like any other, which
    /// is why the documentation asks for a title or a class rather than an
    /// executable that also owns every other window of the application.
    fn claim_for_waiting_scratchpad(&mut self, info: &WindowInfo) -> bool {
        if !self.manage_classes.is_empty() && !self.class_is_forced(&info.class) {
            return false;
        }
        let rule = rule_info(info);
        let Some(index) = self
            .scratchpads
            .iter()
            .position(|pad| pad.is_waiting() && pad.config.rule.matches(&rule))
        else {
            return false;
        };
        self.scratchpads[index].launched = None;
        if self.out_of_reach(info) {
            tracing::warn!(hwnd = %info.hwnd, name = %self.scratchpads[index].config.name, "the scratchpad window runs as administrator, leaving it alone");
            return false;
        }
        tracing::info!(hwnd = %info.hwnd, title = %info.title, name = %self.scratchpads[index].config.name, "the scratchpad window opened");
        self.take_into_scratchpad(index, info.hwnd);
        // The user started it with a key and is waiting for it, so it takes
        // the keyboard even over a fullscreen window.
        let was = std::mem::replace(&mut self.asked_by_user, true);
        let response = self.summon_scratchpad(index);
        self.asked_by_user = was;
        if let Some(message) = response.error_message() {
            tracing::warn!(hwnd = %info.hwnd, message, "could not show the scratchpad window");
        }
        true
    }

    /// Makes `hwnd` the window of a scratchpad, out of the model if it was in.
    fn take_into_scratchpad(&mut self, index: usize, hwnd: Hwnd) {
        if self.core.is_managed(window_id(hwnd)) {
            self.unmanage(hwnd, "taken by a scratchpad");
        }
        let pad = &mut self.scratchpads[index];
        pad.hwnd = Some(hwnd);
        pad.launched = None;
    }

    /// Puts a window that is no longer a scratchpad back where it came from:
    /// on screen, and into the layout if the rules take it.
    fn give_back(&mut self, hwnd: Hwnd) {
        if self.we_hid(hwnd) {
            self.show_window(hwnd);
        }
        self.window_appeared(hwnd);
    }

    /// Shows a scratchpad centred on the focused monitor and focuses it.
    ///
    /// Placed while it is still cloaked, so it never flashes up where it was
    /// last hidden. A window coming from a screen at another DPI is placed a
    /// second time once it is visible: Windows rescales it as it crosses, and
    /// the application answers the change with a size of its own choosing.
    fn summon_scratchpad(&mut self, index: usize) -> Response {
        let Some(hwnd) = self.scratchpads[index].hwnd else {
            return Response::error("the scratchpad holds no window");
        };
        let info = match self.platform.window_info(hwnd) {
            Ok(info) => info,
            Err(e) => return Response::error(e),
        };
        let monitor = self.core.focused_monitor_idx();
        let workspace = self
            .core
            .monitors()
            .get(monitor)
            .map_or(0, Monitor::focused_workspace_idx);
        let Some(area) = self.core.work_area_for(monitor, workspace) else {
            return Response::error("no monitor is focused");
        };
        let rect = self.scratchpads[index].config.rect_in(area);
        let dpi_of = |index: Option<usize>| {
            index
                .and_then(|index| self.core.monitors().get(index))
                .map(|display| display.dpi)
        };
        let from = dpi_of(
            info.monitor
                .and_then(|id| self.core.monitor_idx_for_id(id.0)),
        );
        let crossing = from != dpi_of(Some(monitor));
        let cloaked_by_us = record(&self.hidden).behaviour_of(hwnd) == Some(HidingBehaviour::Cloak);

        self.ask([hwnd]);
        // A window the user minimized is not brought back by an uncloak.
        if info.minimized
            && !self.we_hid(hwnd)
            && let Err(e) = self.platform.show(hwnd, ShowState::Restore)
        {
            tracing::debug!(%hwnd, error = %e, "could not restore the scratchpad window");
        }
        self.place_scratchpad(hwnd, rect);
        self.show_window(hwnd);
        if self.we_hid(hwnd) {
            return Response::error("the scratchpad window refused to come back on screen");
        }
        // A minimized or hidden window only takes its place once it is shown.
        if crossing || !cloaked_by_us {
            self.place_scratchpad(hwnd, rect);
        }
        self.focus_hwnd(hwnd);
        self.draw_visuals();
        tracing::info!(%hwnd, monitor, name = %self.scratchpads[index].config.name, "scratchpad shown");
        Response::Ok
    }

    /// Takes a scratchpad off screen. With `refocus`, the keyboard goes back
    /// to the window the model has focused, since nothing else will take it.
    fn dismiss_scratchpad(&mut self, index: usize, refocus: bool) -> Response {
        let Some(hwnd) = self.scratchpads[index].hwnd else {
            return Response::error("the scratchpad holds no window");
        };
        self.hide_window(hwnd);
        if !self.we_hid(hwnd) {
            return Response::error("the scratchpad window could not be taken off screen");
        }
        if self.foreground == Some(hwnd) {
            self.foreground = None;
        }
        if refocus {
            match self.core.focused_window_id() {
                Some(id) => {
                    self.focus_hwnd(handle(id));
                }
                None => {
                    self.ask(self.platform.foreground_window());
                    if let Err(e) = self.platform.focus_desktop() {
                        tracing::debug!(error = %e, "could not take the keyboard off the scratchpad");
                    }
                }
            }
        }
        self.draw_visuals();
        tracing::info!(%hwnd, name = %self.scratchpads[index].config.name, "scratchpad hidden");
        Response::Ok
    }

    /// Moves a scratchpad window, without animation: it is off screen or about
    /// to be focused, and there is nothing to watch.
    fn place_scratchpad(&mut self, hwnd: Hwnd, rect: Rect) {
        self.ask([hwnd]);
        self.placed.borrow_mut().insert(hwnd, rect);
        let placement = crate::platform::WindowPlacement::new(hwnd, rect);
        if let Err(e) = self.platform.set_position(&placement) {
            tracing::debug!(%hwnd, error = %e, "could not place the scratchpad window");
        }
    }

    /// Hides a scratchpad whose window just lost the keyboard to another
    /// application.
    ///
    /// A window of the same process is not another application: a settings
    /// dialog or a second window of the scratchpad's own program must not take
    /// the scratchpad away from under itself.
    fn scratchpad_lost_focus(&mut self, previous: Option<Hwnd>, now: Hwnd) {
        let Some(before) = previous.filter(|before| *before != now) else {
            return;
        };
        let Some(index) = self.scratchpad_holding(before) else {
            return;
        };
        if self.core.is_paused
            || !self.scratchpads[index].config.hides_on_focus_loss()
            || self.we_hid(before)
        {
            return;
        }
        let pid = |hwnd: Hwnd| self.platform.window_info(hwnd).ok().map(|info| info.pid);
        if let (Some(a), Some(b)) = (pid(before), pid(now))
            && a != 0
            && a == b
        {
            return;
        }
        let response = self.dismiss_scratchpad(index, false);
        if let Some(message) = response.error_message() {
            tracing::debug!(%before, message, "could not hide the scratchpad on focus loss");
        }
    }

    /// Starts a scratchpad's command, or in tests writes down that it would,
    /// and says whether it was started.
    fn launch_scratchpad(&self, line: &str) -> bool {
        #[cfg(test)]
        {
            if let Ok(mut launched) = self.launched.lock() {
                launched.push(line.to_owned());
            }
            !self.launch_fails.load(std::sync::atomic::Ordering::Relaxed)
        }
        #[cfg(not(test))]
        if self.session.dry_run {
            tracing::info!(line, "dry run: the scratchpad command was not started");
            true
        } else {
            crate::events::hotkey::run_shell(mochi_hotkey::Shell::Cmd, line)
        }
    }

    /// `toggle-scratchpad`: show it here, move it here, or hide it.
    fn toggle_scratchpad(&mut self, name: &str) -> Response {
        if self.core.is_paused {
            return Response::error(PAUSED);
        }
        let index = match self.scratchpad_or_error(name) {
            Ok(index) => index,
            Err(response) => return response,
        };
        self.forget_closed_scratchpad(index);
        let Some(hwnd) = self.scratchpads[index].hwnd else {
            return self.find_or_start_scratchpad(index);
        };
        if self.platform.outranks_us(hwnd) {
            return Response::error(SCRATCHPAD_ELEVATED);
        }
        if self.was_hidden_by_its_program(hwnd) {
            return self.reopen_scratchpad(index, hwnd);
        }
        if self.we_hid(hwnd) || !self.platform.is_on_screen(hwnd) {
            return self.summon_scratchpad(index);
        }
        let info = self.platform.window_info(hwnd).ok();
        if info.as_ref().is_some_and(|info| info.minimized) {
            return self.summon_scratchpad(index);
        }
        // On screen: away when it is on the screen being looked at, over here
        // when it is on another one.
        let there = info
            .and_then(|info| info.monitor)
            .and_then(|id| self.core.monitor_idx_for_id(id.0));
        if there.is_some_and(|there| there != self.core.focused_monitor_idx()) {
            self.summon_scratchpad(index)
        } else {
            self.dismiss_scratchpad(index, true)
        }
    }

    /// Whether the program took its window off screen, as one does that closes
    /// to the tray. Hidden by Mochi in the same way, the two look alike.
    fn was_hidden_by_its_program(&self, hwnd: Hwnd) -> bool {
        record(&self.hidden).behaviour_of(hwnd) != Some(HidingBehaviour::Hide)
            && self
                .platform
                .window_info(hwnd)
                .is_ok_and(|info| !info.visible)
    }

    /// A toggle for a scratchpad whose program hid the window. Started again it
    /// shows the window itself, or opens another. Without a command, Mochi
    /// shows it.
    fn reopen_scratchpad(&mut self, index: usize, hwnd: Hwnd) -> Response {
        // What Mochi did to it as well has to go first.
        if self.we_hid(hwnd) {
            self.show_window(hwnd);
        }
        if self.scratchpads[index].config.command.is_some() {
            tracing::info!(%hwnd, name = %self.scratchpads[index].config.name, "the program hid the scratchpad window");
            self.scratchpads[index].hwnd = None;
            return self.find_or_start_scratchpad(index);
        }
        self.ask([hwnd]);
        if let Err(e) = self.platform.show(hwnd, ShowState::ShowNoActivate) {
            return Response::error(e);
        }
        self.summon_scratchpad(index)
    }

    /// A toggle for a scratchpad that holds no window: take one that already
    /// matches, or start the command and wait for its window.
    fn find_or_start_scratchpad(&mut self, index: usize) -> Response {
        // One that is already open wins over starting a second copy: the
        // window a previous session left behind, or one the user opened.
        let rule = self.scratchpads[index].config.rule.clone();
        let found = self
            .platform
            .windows()
            .unwrap_or_default()
            .into_iter()
            .find(|info| {
                // A tiled window counts even while its workspace is hidden:
                // cloaked, it is no candidate, and passing it over would start
                // a second copy of what is already running one screen away.
                self.scratchpad_holding(info.hwnd).is_none()
                    && (self.could_manage(info) || self.core.is_managed(window_id(info.hwnd)))
                    && rule.matches(&rule_info(info))
            });
        if let Some(info) = found {
            if self.out_of_reach(&info) {
                return Response::error(SCRATCHPAD_ELEVATED);
            }
            self.take_into_scratchpad(index, info.hwnd);
            return self.summon_scratchpad(index);
        }

        let pad = &self.scratchpads[index];
        if pad.is_waiting() {
            tracing::info!(name = %pad.config.name, "the scratchpad command is still starting");
            return Response::Ok;
        }
        let Some(line) = pad.config.command.clone() else {
            return Response::error(format!(
                "no window matches the scratchpad {:?} and it has no command to start one",
                pad.config.name
            ));
        };
        let brought_none = pad.brought_no_window();
        tracing::info!(name = %pad.config.name, line, "starting the scratchpad command");
        if !self.launch_scratchpad(&line) {
            return Response::error("the scratchpad command could not be started");
        }
        self.scratchpads[index].launched = Some(std::time::Instant::now());
        match brought_none {
            Some(problem) => Response::error(format!("{problem}, it was started again")),
            None => Response::Ok,
        }
    }

    /// `scratchpad-claim`: the focused window becomes the scratchpad's.
    fn claim_scratchpad(&mut self, name: &str) -> Response {
        if self.core.is_paused {
            return Response::error(PAUSED);
        }
        let index = match self.scratchpad_or_error(name) {
            Ok(index) => index,
            Err(response) => return response,
        };
        let Some(hwnd) = self
            .foreground
            .or_else(|| self.platform.foreground_window())
        else {
            return Response::error("no window is focused");
        };
        if let Some(other) = self.scratchpad_holding(hwnd) {
            if other == index {
                return Response::Ok;
            }
            return Response::error(format!(
                "the focused window already belongs to the scratchpad {:?}",
                self.scratchpads[other].config.name
            ));
        }
        let info = match self.platform.window_info(hwnd) {
            Ok(info) => info,
            Err(e) => return Response::error(e),
        };
        // `--manage-class` promises that nothing else on the desktop is
        // touched, and a claim is no exception to it.
        if !self.manage_classes.is_empty() && !self.class_is_forced(&info.class) {
            return Response::error(
                "this mochi was started with --manage-class and the focused window's class was not named",
            );
        }
        if self.out_of_reach(&info) {
            return Response::error(SCRATCHPAD_ELEVATED);
        }
        if let Err(reason) = is_manageable_with(&info, true)
            && !reason.is_overridable()
        {
            return Response::error(format!(
                "the focused window cannot be a scratchpad: {reason}"
            ));
        }
        // The window it held until now goes back to the layout rather than
        // staying hidden with no key left to bring it back.
        self.forget_closed_scratchpad(index);
        if let Some(old) = self.scratchpads[index].hwnd.take() {
            self.give_back(old);
        }
        tracing::info!(%hwnd, title = %info.title, name, "claimed for a scratchpad");
        self.take_into_scratchpad(index, hwnd);
        self.summon_scratchpad(index)
    }

    /// `scratchpad-release`: the window goes back to the layout.
    fn release_scratchpad(&mut self, name: &str) -> Response {
        if self.core.is_paused {
            return Response::error(PAUSED);
        }
        let index = match self.scratchpad_or_error(name) {
            Ok(index) => index,
            Err(response) => return response,
        };
        self.forget_closed_scratchpad(index);
        let pad = &mut self.scratchpads[index];
        pad.launched = None;
        let Some(hwnd) = pad.hwnd.take() else {
            return Response::error(format!(
                "the scratchpad {:?} holds no window",
                pad.config.name
            ));
        };
        tracing::info!(%hwnd, name, "released from a scratchpad");
        self.give_back(hwnd);
        if self.platform.window_info(hwnd).is_ok() {
            self.focus_hwnd(hwnd);
            self.window_focused(hwnd);
        }
        Response::Ok
    }

    /// Asks the programs behind these windows whether they answer, before
    /// something is written to them. A change set asks each window once.
    fn ask(&mut self, windows: impl IntoIterator<Item = Hwnd>) {
        let fresh: Vec<Hwnd> = match &mut self.asked {
            Some(asked) => windows
                .into_iter()
                .filter(|hwnd| asked.insert(*hwnd))
                .collect(),
            None => windows.into_iter().collect(),
        };
        if !fresh.is_empty() {
            self.platform.ask(&fresh);
        }
    }

    /// [`Self::draw_visuals`] without its check for a pause.
    fn draw(&mut self) {
        let targets = self.visuals_targets();
        self.ask(self.visuals.fades_due(&targets));
        self.visuals.update(&targets);
    }

    /// Puts every faded window back and drops the borders.
    fn clear_visuals(&mut self) {
        self.ask(self.visuals.faded());
        self.visuals.clear();
    }

    /// Redraws the borders and the transparency for the desktop as it is now.
    fn draw_visuals(&mut self) {
        if self.core.is_paused {
            return;
        }
        self.draw();
    }

    /// Adds the scratchpads on screen to a borders and transparency pass.
    ///
    /// The one holding the keyboard draws as a floating window and takes the
    /// focused border from whichever tile had it; one left on screen without
    /// the keyboard is an unfocused window like any other.
    fn push_scratchpad_targets(&self, targets: &mut crate::visuals::VisualsTargets) {
        use mochi_render::BorderKind;

        let opaque = |hwnd: Hwnd| {
            self.platform
                .window_info(hwnd)
                .is_ok_and(|info| stays_opaque(&self.core.rules, &info))
        };
        for hwnd in self.scratchpads.iter().filter_map(|pad| pad.hwnd) {
            if self.we_hid(hwnd) || !self.platform.is_on_screen(hwnd) {
                continue;
            }
            let Ok(info) = self.platform.window_info(hwnd) else {
                continue;
            };
            if self.foreground == Some(hwnd) {
                for entry in &mut targets.tiled {
                    if entry.2 != BorderKind::Unfocused {
                        entry.2 = BorderKind::Unfocused;
                        if !opaque(entry.0) && !targets.unfocused.contains(&entry.0) {
                            targets.unfocused.push(entry.0);
                        }
                    }
                }
                targets.focused = Some(hwnd);
                targets
                    .tiled
                    .push((hwnd, info.visible_frame(), BorderKind::Floating));
            } else {
                if !opaque(hwnd) {
                    targets.unfocused.push(hwnd);
                }
                targets
                    .tiled
                    .push((hwnd, info.visible_frame(), BorderKind::Unfocused));
            }
        }
    }

    // -----------------------------------------------------------------
    // the rest of the surface
    // -----------------------------------------------------------------

    /// Recomputes every layout and applies it.
    pub fn retile(&mut self) {
        match self.core.retile() {
            Ok(changes) => self.apply_changes(changes),
            Err(e) => tracing::error!(error = %e, "could not retile"),
        }
    }

    /// Turns computed rectangles into one batched window move.
    ///
    /// The only place that writes a position, and a no-op under `--dry-run`
    /// because the platform swallows the call.
    pub fn apply_layout(&self, placements: &[(Hwnd, Rect)]) {
        if self.core.is_paused || placements.is_empty() {
            return;
        }
        self.placed.borrow_mut().extend(placements.iter().copied());
        self.visuals.apply_layout(placements);
    }

    /// Re-reads the configuration file and applies it to the model.
    ///
    /// The hotkey file goes with it: a user who presses reload after editing
    /// their setup means both files, and saving either one is noticed on its
    /// own anyway.
    ///
    /// # Errors
    ///
    /// When the configuration file did not parse. Nothing was read from it, so
    /// no `reload` is announced either: a subscriber that redraws on one would
    /// be redrawing for settings that never changed.
    ///
    /// When the rules file cannot be read or parsed, or the hotkey file gives no key, once the configuration is applied.
    pub fn reload_config(&mut self) -> Result<()> {
        let path = self.session.config_path().to_path_buf();
        let before = self.focus();
        let loaded = self.load_config();
        let unreadable = self.reload_hotkeys();
        let rules_problem = loaded?;
        self.notify(NotificationEvent::Reload {
            path: path.display().to_string(),
        });
        // Before the recheck, which announces what it moves itself.
        self.announce(before);
        // Before the retile: a reload that turned passthrough off, or added an
        // ignore rule for the window, hands its monitor back in the same pass.
        self.recheck_fullscreen("the configuration changed");
        self.retile();
        let problems: Vec<String> = rules_problem
            .map(|problem| format!("{problem}. The rest of the configuration was applied."))
            .into_iter()
            .chain(unreadable)
            .collect();
        if problems.is_empty() {
            Ok(())
        } else {
            Err(anyhow::anyhow!(problems.join(" ")))
        }
    }

    /// Uncloaks and restores everything Mochi took off screen.
    ///
    /// Delegates to the closure installed by
    /// [`WindowManager::install_restore_hook`] so that the panic hook and this
    /// call always do exactly the same thing.
    pub fn restore_all(&mut self) {
        crate::safety::restore_all();
    }

    /// Re-enumerates the monitors into the model.
    pub fn refresh_monitors(&mut self) {
        match self.platform.monitors() {
            Ok(monitors) => {
                for m in &monitors {
                    tracing::debug!(
                        device = %m.device_name,
                        description = %m.device_description,
                        width = m.size.width(),
                        height = m.size.height(),
                        dpi = m.dpi,
                        primary = m.primary,
                        "monitor"
                    );
                }
                self.rebuild_monitors(&monitors, None);
            }
            Err(e) => tracing::error!(error = %e, "could not enumerate monitors"),
        }
    }

    // -----------------------------------------------------------------
    // notifications
    // -----------------------------------------------------------------

    fn focus(&self) -> Focus {
        let (monitor, workspace) = self.core.focused_indices().unwrap_or((0, 0));
        let arrangements = self
            .core
            .monitors()
            .iter()
            .enumerate()
            .flat_map(|(m, display)| {
                display.workspaces().iter().enumerate().map(move |(w, ws)| {
                    (
                        WorkspaceRef::new(m, w),
                        ws.effective_layout(),
                        ws.layout_flip,
                    )
                })
            })
            .collect();
        Focus {
            monitor,
            workspace,
            window: self.core.focused_window_id(),
            arrangements,
        }
    }

    /// Tells the subscribers what moved since `before`.
    fn announce(&mut self, before: Focus) {
        let after = self.focus();
        if (before.monitor, before.workspace) != (after.monitor, after.workspace) {
            let name = self
                .core
                .monitors()
                .get(after.monitor)
                .map(|display| display.workspace_name(after.workspace));
            self.notify(NotificationEvent::WorkspaceChange {
                monitor: after.monitor,
                workspace: after.workspace,
                name,
            });
        }
        if before.window != after.window {
            let window = after
                .window
                .and_then(|id| self.core.window(id))
                .map(|w| WindowRef::new(w.id.get() as i64, w.title.clone(), w.exe.clone()));
            self.notify(NotificationEvent::FocusChange { window });
        }
        for (at, layout, flip) in &after.arrangements {
            let was = before.arrangements.iter().find(|(place, ..)| place == at);
            if was.is_some_and(|(_, l, f)| (l, f) != (layout, flip)) {
                self.notify(NotificationEvent::LayoutChange {
                    monitor: at.monitor,
                    workspace: at.workspace,
                    layout: layout.to_string(),
                });
            }
        }
    }

    fn notify(&self, event: NotificationEvent) {
        #[cfg(test)]
        if let Ok(mut sent) = self.sent.lock() {
            sent.push(event.clone());
        }
        self.subscribers.notify(Notification::new(event));
    }

    /// The layouts every `layout-change` notification so far carried.
    #[cfg(test)]
    fn layout_changes(&self) -> Vec<String> {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                NotificationEvent::LayoutChange { layout, .. } => Some(layout.clone()),
                _ => None,
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// conversions
// ---------------------------------------------------------------------------

/// The model's handle for a window.
const fn window_id(hwnd: Hwnd) -> WindowId {
    WindowId(hwnd.0)
}

/// The platform's handle for a window.
const fn handle(id: WindowId) -> Hwnd {
    Hwnd(id.0)
}

/// Whether a drag from `before` to `after` was a resize rather than a move.
///
/// A resize grip moves one edge of an axis, or none, and leaves the other
/// where it was; a move carries both edges of at least one axis along. The
/// size alone is not enough: a window carried onto a monitor of another DPI
/// comes out a different size as well.
fn was_resized(before: Rect, after: Rect) -> bool {
    let sized = before.width() != after.width() || before.height() != after.height();
    let kept_x = before.left == after.left || before.right == after.right;
    let kept_y = before.top == after.top || before.bottom == after.bottom;
    sized && kept_x && kept_y
}

/// Whether a window is one of the browser engine family, whose content
/// does not reliably survive a display change. See [`Redraw`].
fn is_browser_engine(class: &str) -> bool {
    class.starts_with(mochi_core::layering::BROWSER_ENGINE_CLASS_PREFIX)
}

fn core_window(info: &WindowInfo) -> Window {
    Window::new(info.hwnd.0)
        .with_title(info.title.clone())
        .with_exe(info.exe.clone())
        .with_class(info.class.clone())
        .with_path(info.path.clone())
}

fn rule_info(info: &WindowInfo) -> RuleInfo<'_> {
    RuleInfo::new(&info.title, &info.class, &info.exe, &info.path)
}

/// `true` when the window keeps full opacity while unfocused.
///
/// Either it cannot be layered without losing its content, which is decided
/// from its own style bits and class so nobody has to name such apps, or a
/// transparency ignore rule names it.
fn stays_opaque(rules: &mochi_core::RuleSets, info: &WindowInfo) -> bool {
    !mochi_core::layering::can_fade(info.ex_style, &info.class)
        || rules.should_stay_opaque(&rule_info(info))
}

fn window_ref(info: &WindowInfo) -> WindowRef {
    WindowRef::new(info.hwnd.as_i64(), info.title.clone(), info.exe.clone())
}

fn apply_monitor_info(monitor: &mut Monitor, info: &MonitorInfo) {
    monitor.id = info.id.0;
    monitor.size = info.size;
    monitor.work_area = info.work_area;
    monitor.dpi = info.dpi;
    monitor.device.clone_from(&info.device_name);
    monitor.device_id.clone_from(&info.device_description);
    monitor.name = info
        .device_name
        .trim_start_matches(r"\\.\")
        .trim()
        .to_owned();
    if monitor.name.is_empty() {
        monitor.name = info.device_description.clone();
    }
}

fn direction_of(direction: mochi_client::Direction) -> mochi_core::Direction {
    match direction {
        mochi_client::Direction::Left => mochi_core::Direction::Left,
        mochi_client::Direction::Right => mochi_core::Direction::Right,
        mochi_client::Direction::Up => mochi_core::Direction::Up,
        mochi_client::Direction::Down => mochi_core::Direction::Down,
    }
}

fn axis_of(axis: mochi_client::Axis) -> mochi_core::Axis {
    match axis {
        mochi_client::Axis::Horizontal => mochi_core::Axis::Horizontal,
        mochi_client::Axis::Vertical => mochi_core::Axis::Vertical,
    }
}

fn sizing_of(sizing: mochi_client::Sizing) -> mochi_core::Sizing {
    match sizing {
        mochi_client::Sizing::Increase => mochi_core::Sizing::Increase,
        mochi_client::Sizing::Decrease => mochi_core::Sizing::Decrease,
    }
}

fn cycle_of(direction: mochi_client::CycleDirection) -> mochi_core::CycleDirection {
    match direction {
        mochi_client::CycleDirection::Next => mochi_core::CycleDirection::Next,
        mochi_client::CycleDirection::Previous => mochi_core::CycleDirection::Previous,
    }
}

fn layout_of(layout: mochi_client::Layout) -> mochi_core::Layout {
    match layout {
        mochi_client::Layout::Bsp => mochi_core::Layout::Bsp,
        mochi_client::Layout::Columns => mochi_core::Layout::Columns,
        mochi_client::Layout::Rows => mochi_core::Layout::Rows,
        mochi_client::Layout::VerticalStack => mochi_core::Layout::VerticalStack,
        mochi_client::Layout::HorizontalStack => mochi_core::Layout::HorizontalStack,
        mochi_client::Layout::UltrawideVerticalStack => mochi_core::Layout::UltrawideVerticalStack,
        mochi_client::Layout::Grid => mochi_core::Layout::Grid,
    }
}

fn identifier_of(identifier: mochi_client::RuleIdentifier) -> ApplicationIdentifier {
    match identifier {
        mochi_client::RuleIdentifier::Exe => ApplicationIdentifier::Exe,
        mochi_client::RuleIdentifier::Class => ApplicationIdentifier::Class,
        mochi_client::RuleIdentifier::Title => ApplicationIdentifier::Title,
        mochi_client::RuleIdentifier::Path => ApplicationIdentifier::Path,
    }
}

fn strategy_of(strategy: mochi_client::MatchingStrategy) -> MatchingStrategy {
    match strategy {
        mochi_client::MatchingStrategy::Equals => MatchingStrategy::Equals,
        mochi_client::MatchingStrategy::Contains => MatchingStrategy::Contains,
        mochi_client::MatchingStrategy::StartsWith => MatchingStrategy::StartsWith,
        mochi_client::MatchingStrategy::EndsWith => MatchingStrategy::EndsWith,
        mochi_client::MatchingStrategy::Regex => MatchingStrategy::Regex,
    }
}

fn container_behaviour_of(
    behaviour: mochi_client::ContainerBehaviour,
) -> mochi_core::model::WindowContainerBehaviour {
    match behaviour {
        mochi_client::ContainerBehaviour::Create => {
            mochi_core::model::WindowContainerBehaviour::Create
        }
        mochi_client::ContainerBehaviour::Append => {
            mochi_core::model::WindowContainerBehaviour::Append
        }
    }
}

fn move_behaviour_of(behaviour: mochi_client::MoveBehaviour) -> mochi_core::model::MoveBehaviour {
    match behaviour {
        mochi_client::MoveBehaviour::Swap => mochi_core::model::MoveBehaviour::Swap,
        mochi_client::MoveBehaviour::Insert => mochi_core::model::MoveBehaviour::Insert,
        mochi_client::MoveBehaviour::NoOp => mochi_core::model::MoveBehaviour::NoOp,
    }
}

fn hiding_behaviour_of(
    behaviour: mochi_client::HidingBehaviour,
) -> mochi_core::model::HidingBehaviour {
    match behaviour {
        mochi_client::HidingBehaviour::Hide => mochi_core::model::HidingBehaviour::Hide,
        mochi_client::HidingBehaviour::Minimize => mochi_core::model::HidingBehaviour::Minimize,
        mochi_client::HidingBehaviour::Cloak => mochi_core::model::HidingBehaviour::Cloak,
    }
}

fn operation_behaviour_of(
    behaviour: mochi_client::OperationBehaviour,
) -> mochi_core::model::OperationBehaviour {
    match behaviour {
        mochi_client::OperationBehaviour::Op => mochi_core::model::OperationBehaviour::Op,
        mochi_client::OperationBehaviour::NoOp => mochi_core::model::OperationBehaviour::NoOp,
    }
}

fn border_style_of(style: mochi_client::BorderStyle) -> mochi_core::config::BorderStyle {
    match style {
        mochi_client::BorderStyle::System => mochi_core::config::BorderStyle::System,
        mochi_client::BorderStyle::Rounded => mochi_core::config::BorderStyle::Rounded,
        mochi_client::BorderStyle::Square => mochi_core::config::BorderStyle::Square,
    }
}

pub(crate) fn animation_style_of(
    style: mochi_client::AnimationStyle,
) -> mochi_core::animation::AnimationStyle {
    use mochi_client::AnimationStyle as Wire;
    use mochi_core::animation::AnimationStyle as Curve;
    match style {
        Wire::Linear => Curve::Linear,
        Wire::EaseInSine => Curve::EaseInSine,
        Wire::EaseOutSine => Curve::EaseOutSine,
        Wire::EaseInOutSine => Curve::EaseInOutSine,
        Wire::EaseInQuad => Curve::EaseInQuad,
        Wire::EaseOutQuad => Curve::EaseOutQuad,
        Wire::EaseInOutQuad => Curve::EaseInOutQuad,
        Wire::EaseInCubic => Curve::EaseInCubic,
        Wire::EaseOutCubic => Curve::EaseOutCubic,
        Wire::EaseInOutCubic => Curve::EaseInOutCubic,
    }
}

/// Flips a boolean setting from a command line `enable`/`disable`.
pub fn boolean(state: BooleanState) -> bool {
    state.is_enabled()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::ShowState;
    use crate::platform::WindowPlacement;
    use crate::platform::types::{MonitorId, style};
    use crate::state::Settings;
    use mochi_core::layout::MinSize;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// The 4K main screen, the one every single monitor test runs on.
    fn main_screen() -> MonitorInfo {
        MonitorInfo {
            id: MonitorId(1),
            device_name: r"\\.\DISPLAY1".into(),
            device_description: "Fake".into(),
            size: Rect::new(0, 0, 3840, 2160),
            work_area: Rect::new(0, 0, 3840, 2112),
            dpi: 144,
            primary: true,
        }
    }

    /// The portrait screen to its right, at a different DPI on purpose: a
    /// cross monitor move that forgets to rescale lands in the wrong place.
    fn portrait_screen() -> MonitorInfo {
        MonitorInfo {
            id: MonitorId(2),
            device_name: r"\\.\DISPLAY2".into(),
            device_description: "Fake portrait".into(),
            size: Rect::new(3840, 0, 4920, 1920),
            work_area: Rect::new(3840, 0, 4920, 1920),
            dpi: 96,
            primary: false,
        }
    }

    /// A platform with no desktop behind it, so the loop can be tested anywhere.
    struct FakePlatform {
        monitors: Mutex<Vec<MonitorInfo>>,
        windows: Mutex<Vec<WindowInfo>>,
        moves: AtomicUsize,
        cloaks: Mutex<Vec<(Hwnd, bool)>>,
        shows: Mutex<Vec<(Hwnd, ShowState)>>,
        focused: Mutex<Vec<Hwnd>>,
        /// How many times the keyboard was handed to the desktop.
        desktop_focus: AtomicUsize,
        placements: Mutex<Vec<(Hwnd, Rect)>>,
        history: Mutex<Vec<(Hwnd, Rect)>>,
        /// Windows that refuse to be positioned, which is what an elevated
        /// window looks like to a process that is not elevated.
        refuses: Mutex<Vec<Hwnd>>,
        /// The refusals [`Platform::take_unreachable`] has not handed over yet,
        /// mirroring the real platform: a refusal is discovered by a failed
        /// move and reported to the model exactly once.
        unreported: Mutex<Vec<Hwnd>>,
        /// Windows that stop answering `window_info` once they are off screen,
        /// which is what a cloaked or hidden window often does.
        vanishing: Mutex<Vec<Hwnd>>,
        /// A crash record to count while a window is being put back.
        record_watch: Mutex<Option<PathBuf>>,
        /// How many entries it held at each of those moments.
        record_seen: Mutex<Vec<usize>>,
        under_pointer: Mutex<Option<Hwnd>>,
        /// Windows names no window in front, as it does in between two.
        nobody_in_front: std::sync::atomic::AtomicBool,
        button_held: std::sync::atomic::AtomicBool,
        /// Windows that refuse to be hidden.
        unhidable: Mutex<Vec<Hwnd>>,
        /// Show calls that fail, each for one window and one state.
        refused_shows: Mutex<Vec<(Hwnd, ShowState)>>,
        /// Windows that stay off screen although the call to show them is Ok.
        stays_hidden: Mutex<Vec<Hwnd>>,
        /// Windows that cannot be uncloaked, the way an elevated one cannot.
        unrestorable: Mutex<Vec<Hwnd>>,
        /// Windows the shell has no view for, so no cloak can ever reach them.
        no_view: Mutex<Vec<Hwnd>>,
        /// Windows whose cloak calls fail for now, the way they do while explorer restarts.
        shell_away: Mutex<Vec<Hwnd>>,
        /// Windows Windows reports as maximized, which a test drives directly
        /// to stand in for the user pressing the maximize button.
        zoomed: Mutex<Vec<Hwnd>>,
        /// The smallest size each window answers it accepts, in logical
        /// pixels. A window not listed has no minimum to speak of.
        minimums: Mutex<Vec<(Hwnd, MinSize)>>,
        /// How many times a window was asked for its minimum size.
        min_size_asks: AtomicUsize,
        /// Where the mouse is, for a drop.
        cursor: Mutex<(i32, i32)>,
        /// Windows whose program is frozen: a call that waits on one stands
        /// still, unless Mochi asked first and posts instead.
        frozen: Mutex<Vec<Hwnd>>,
        silent: crate::platform::Silent,
        /// Every window asked whether it answers.
        asks: Mutex<Vec<Hwnd>>,
        /// The frozen windows something waited for.
        waited: Mutex<Vec<Hwnd>>,
        /// Every window asked to close.
        closes: Mutex<Vec<Hwnd>>,
    }

    impl FakePlatform {
        fn new(windows: Vec<WindowInfo>) -> Self {
            Self::with_monitors(windows, vec![main_screen()])
        }

        fn with_monitors(windows: Vec<WindowInfo>, monitors: Vec<MonitorInfo>) -> Self {
            Self {
                monitors: Mutex::new(monitors),
                windows: Mutex::new(windows),
                moves: AtomicUsize::new(0),
                cloaks: Mutex::new(Vec::new()),
                shows: Mutex::new(Vec::new()),
                focused: Mutex::new(Vec::new()),
                desktop_focus: AtomicUsize::new(0),
                placements: Mutex::new(Vec::new()),
                history: Mutex::new(Vec::new()),
                refuses: Mutex::new(Vec::new()),
                unreported: Mutex::new(Vec::new()),
                vanishing: Mutex::new(Vec::new()),
                record_watch: Mutex::new(None),
                record_seen: Mutex::new(Vec::new()),
                under_pointer: Mutex::new(None),
                nobody_in_front: false.into(),
                button_held: false.into(),
                unhidable: Mutex::new(Vec::new()),
                refused_shows: Mutex::new(Vec::new()),
                stays_hidden: Mutex::new(Vec::new()),
                unrestorable: Mutex::new(Vec::new()),
                no_view: Mutex::new(Vec::new()),
                shell_away: Mutex::new(Vec::new()),
                zoomed: Mutex::new(Vec::new()),
                minimums: Mutex::new(Vec::new()),
                min_size_asks: AtomicUsize::new(0),
                cursor: Mutex::new((0, 0)),
                frozen: Mutex::new(Vec::new()),
                silent: crate::platform::Silent::new(),
                asks: Mutex::new(Vec::new()),
                waited: Mutex::new(Vec::new()),
                closes: Mutex::new(Vec::new()),
            }
        }

        fn freeze(&self, hwnd: Hwnd) {
            self.frozen.lock().unwrap().push(hwnd);
        }

        fn thaw(&self) {
            self.frozen.lock().unwrap().clear();
        }

        /// What a call that waits on the window's thread does.
        fn waits_for(&self, hwnd: Hwnd) {
            let frozen = |hwnd| self.frozen.lock().unwrap().contains(&hwnd);
            if !frozen(hwnd) || self.is_behind(hwnd) {
                return;
            }
            self.waited.lock().unwrap().push(hwnd);
            let since = std::time::Instant::now();
            while frozen(hwnd) && since.elapsed() < std::time::Duration::from_secs(2) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }

        /// Puts the mouse somewhere, the way a drag leaves it.
        fn points_at(&self, x: i32, y: i32) {
            *self.cursor.lock().unwrap() = (x, y);
        }

        /// The window will not be made smaller than this, in logical pixels,
        /// and says so when it is asked.
        fn insists_on(&self, hwnd: Hwnd, width: i32, height: i32) {
            let mut minimums = self.minimums.lock().unwrap();
            minimums.retain(|(other, _)| *other != hwnd);
            minimums.push((hwnd, MinSize { width, height }));
        }

        fn last_placements(&self) -> Vec<(Hwnd, Rect)> {
            self.placements.lock().unwrap().clone()
        }

        /// Plugs a screen in or pulls it out. The daemon only notices on the
        /// next monitor event, exactly like a real display change.
        fn set_monitors(&self, monitors: Vec<MonitorInfo>) {
            *self.monitors.lock().unwrap() = monitors;
        }

        /// The user pressed the maximize button on this window.
        fn user_maximizes(&self, hwnd: Hwnd) {
            self.zoomed.lock().unwrap().push(hwnd);
        }

        /// And pressed restore again.
        fn user_restores(&self, hwnd: Hwnd) {
            self.zoomed.lock().unwrap().retain(|other| *other != hwnd);
        }

        /// Makes one window unpositionable from now on.
        fn refuse(&self, hwnd: Hwnd) {
            self.refuses.lock().unwrap().push(hwnd);
        }

        /// Makes one window unreadable from the moment it goes off screen.
        fn vanish_when_hidden(&self, hwnd: Hwnd) {
            self.vanishing.lock().unwrap().push(hwnd);
        }

        /// Counts the entries of the crash record on every call that cloaks,
        /// hides or shows a window from now on.
        fn watch_record(&self, path: &Path) {
            *self.record_watch.lock().unwrap() = Some(path.to_path_buf());
        }

        /// Notes how many entries the watched record has at this moment.
        fn watched_record(&self) {
            if let Some(path) = self.record_watch.lock().unwrap().clone() {
                let count = crate::recover::load(&path).map_or(0, |entries| entries.len());
                self.record_seen.lock().unwrap().push(count);
            }
        }

        /// Makes one window impossible to put back on screen.
        fn cannot_be_restored(&self, hwnd: Hwnd) {
            self.unrestorable.lock().unwrap().push(hwnd);
        }

        /// Drops a window that was told to vanish once it is off screen.
        fn went_off_screen(&self, hwnd: Hwnd) {
            if self.vanishing.lock().unwrap().contains(&hwnd) {
                self.windows.lock().unwrap().retain(|w| w.hwnd != hwnd);
            }
        }

        /// Sets or removes the window's `NoTiling` property, the way the
        /// program that placed it would. No event is raised for it.
        fn mark_no_tiling(&self, hwnd: Hwnd, marked: bool) {
            if let Some(w) = self
                .windows
                .lock()
                .unwrap()
                .iter_mut()
                .find(|w| w.hwnd == hwnd)
            {
                w.no_tiling = marked;
            }
        }

        /// Forgets every move made so far.
        fn clear_history(&self) {
            self.history.lock().unwrap().clear();
        }

        /// The window moved without Mochi: the application placed it itself,
        /// or the user dragged it.
        fn moves_by_itself(&self, hwnd: Hwnd, rect: Rect) {
            if let Some(w) = self
                .windows
                .lock()
                .unwrap()
                .iter_mut()
                .find(|w| w.hwnd == hwnd)
            {
                w.rect = rect;
                w.frame = rect;
            }
        }

        /// The last rectangle one window was moved to, in any batch.
        fn rect_of(&self, hwnd: Hwnd) -> Option<Rect> {
            self.history
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|(h, _)| *h == hwnd)
                .map(|&(_, rect)| rect)
        }
    }

    impl Platform for FakePlatform {
        fn name(&self) -> &'static str {
            "fake"
        }
        fn monitors(&self) -> Result<Vec<MonitorInfo>> {
            Ok(self.monitors.lock().unwrap().clone())
        }
        fn windows(&self) -> Result<Vec<WindowInfo>> {
            Ok(self.windows.lock().unwrap().clone())
        }
        fn window_info(&self, hwnd: Hwnd) -> Result<WindowInfo> {
            self.windows
                .lock()
                .unwrap()
                .iter()
                .find(|w| w.hwnd == hwnd)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("no such window"))
        }
        fn foreground_window(&self) -> Option<Hwnd> {
            if self.nobody_in_front.load(Ordering::SeqCst) {
                return None;
            }
            self.windows.lock().unwrap().first().map(|w| w.hwnd)
        }
        fn window_at(&self, _x: i32, _y: i32) -> Option<Hwnd> {
            *self.under_pointer.lock().unwrap()
        }
        fn is_button_held(&self) -> bool {
            self.button_held.load(Ordering::SeqCst)
        }
        fn cursor_position(&self) -> Result<(i32, i32)> {
            Ok(*self.cursor.lock().unwrap())
        }

        fn is_maximized(&self, hwnd: Hwnd) -> bool {
            // Like `IsZoomed`, false while minimized; the window remembers it.
            !self.is_minimized(hwnd) && self.zoomed.lock().unwrap().contains(&hwnd)
        }
        fn window_shape(&self, hwnd: Hwnd) -> Option<crate::platform::WindowShape> {
            self.windows
                .lock()
                .unwrap()
                .iter()
                .find(|w| w.hwnd == hwnd)
                .map(|w| crate::platform::WindowShape {
                    style: w.style,
                    rect: w.rect,
                })
        }
        fn min_size(&self, hwnd: Hwnd) -> Option<MinSize> {
            self.min_size_asks.fetch_add(1, Ordering::SeqCst);
            self.minimums
                .lock()
                .unwrap()
                .iter()
                .find(|(other, _)| *other == hwnd)
                .map(|&(_, min)| min)
        }
        fn outranks_us(&self, hwnd: Hwnd) -> bool {
            // Mirrors the real thing: the executable is unreadable for exactly
            // the windows whose process Mochi may not open.
            self.windows
                .lock()
                .unwrap()
                .iter()
                .find(|w| w.hwnd == hwnd)
                .is_some_and(|w| w.exe.is_empty())
        }
        fn is_on_screen(&self, hwnd: Hwnd) -> bool {
            // A handle the fake desktop no longer holds answers true, the way
            // the real one does: that window is gone, not hidden.
            self.windows
                .lock()
                .unwrap()
                .iter()
                .find(|w| w.hwnd == hwnd)
                .is_none_or(|w| w.visible && !w.cloaked)
        }
        fn is_minimized(&self, hwnd: Hwnd) -> bool {
            self.window_info(hwnd).is_ok_and(|w| w.minimized)
        }
        fn no_tiling(&self, hwnd: Hwnd) -> bool {
            self.windows
                .lock()
                .unwrap()
                .iter()
                .any(|w| w.hwnd == hwnd && w.no_tiling)
        }
        fn ask(&self, windows: &[Hwnd]) {
            self.asks.lock().unwrap().extend_from_slice(windows);
            let frozen = self.frozen.lock().unwrap().clone();
            self.silent.ask(windows, |hwnd| !frozen.contains(&hwnd));
        }
        fn is_silent(&self, hwnd: Hwnd) -> bool {
            self.silent.contains(hwnd)
        }
        fn is_behind(&self, hwnd: Hwnd) -> bool {
            self.silent.is_behind(hwnd)
        }
        fn set_positions(&self, placements: &[WindowPlacement]) -> Result<()> {
            for placement in placements {
                self.waits_for(placement.hwnd);
            }
            // The real platform falls back to one window at a time when a
            // batch is refused, so the windows it can move still move and only
            // the rest is reported. This mirrors that.
            let refused = self.refuses.lock().unwrap().clone();
            let (allowed, denied): (Vec<_>, Vec<_>) = placements
                .iter()
                .map(|p| (p.hwnd, p.rect))
                .partition(|(hwnd, _)| !refused.contains(hwnd));
            self.moves.fetch_add(allowed.len(), Ordering::SeqCst);
            *self.placements.lock().unwrap() = allowed.clone();
            self.history.lock().unwrap().extend(allowed);
            if denied.is_empty() {
                Ok(())
            } else {
                let mut unreported = self.unreported.lock().unwrap();
                unreported.extend(denied.iter().map(|&(hwnd, _)| hwnd));
                Err(anyhow::anyhow!(
                    "{} of {} windows could not be positioned",
                    denied.len(),
                    placements.len()
                ))
            }
        }
        fn take_unreachable(&self) -> Vec<Hwnd> {
            std::mem::take(&mut *self.unreported.lock().unwrap())
        }

        fn set_cloaked(&self, hwnd: Hwnd, cloaked: bool) -> Result<()> {
            self.watched_record();
            if !cloaked && self.unrestorable.lock().unwrap().contains(&hwnd) {
                return Err(anyhow::anyhow!("this window cannot be uncloaked"));
            }
            if self.no_view.lock().unwrap().contains(&hwnd) {
                return Err(anyhow::Error::new(CloakUnsupported));
            }
            if self.shell_away.lock().unwrap().contains(&hwnd) {
                return Err(anyhow::anyhow!("the shell could not cloak the window"));
            }
            self.cloaks.lock().unwrap().push((hwnd, cloaked));
            if cloaked {
                self.went_off_screen(hwnd);
            }
            Ok(())
        }
        fn show(&self, hwnd: Hwnd, state: ShowState) -> Result<()> {
            self.waits_for(hwnd);
            self.shows.lock().unwrap().push((hwnd, state));
            self.watched_record();
            if state == ShowState::Hide && self.unhidable.lock().unwrap().contains(&hwnd) {
                return Err(anyhow::anyhow!("this window cannot be hidden"));
            }
            if self.refused_shows.lock().unwrap().contains(&(hwnd, state)) {
                return Err(anyhow::anyhow!("ShowWindowAsync failed"));
            }
            let taken_away = matches!(
                state,
                ShowState::Hide | ShowState::Minimize | ShowState::MinimizeNoActivate
            );
            // Windows reports no failure for a call it refused.
            if taken_away || !self.stays_hidden.lock().unwrap().contains(&hwnd) {
                let mut windows = self.windows.lock().unwrap();
                if let Some(w) = windows.iter_mut().find(|w| w.hwnd == hwnd) {
                    // `SW_SHOWNOACTIVATE` brings a minimized window back at its normal size.
                    if w.minimized
                        && matches!(
                            state,
                            ShowState::RestoreNoActivate | ShowState::ShowNoActivate
                        )
                    {
                        self.zoomed.lock().unwrap().retain(|other| *other != hwnd);
                    }
                    match state {
                        ShowState::Hide => w.visible = false,
                        ShowState::Minimize | ShowState::MinimizeNoActivate => w.minimized = true,
                        // The second is the same call as the third.
                        ShowState::Restore
                        | ShowState::RestoreNoActivate
                        | ShowState::ShowNoActivate
                        | ShowState::Maximize => {
                            w.visible = true;
                            w.minimized = false;
                        }
                    }
                }
            }
            if taken_away {
                self.went_off_screen(hwnd);
            }
            Ok(())
        }
        fn focus(&self, hwnd: Hwnd) -> Result<()> {
            if let Some(front) = self.foreground_window() {
                self.waits_for(front);
            }
            self.waits_for(hwnd);
            self.focused.lock().unwrap().push(hwnd);
            Ok(())
        }
        fn focus_desktop(&self) -> Result<()> {
            self.desktop_focus.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn close(&self, hwnd: Hwnd) -> Result<()> {
            self.closes.lock().unwrap().push(hwnd);
            Ok(())
        }
        fn set_transparency(&self, hwnd: Hwnd, alpha: Option<u8>) -> Result<()> {
            self.waits_for(hwnd);
            if alpha.is_none() && self.is_silent(hwnd) {
                return Err(anyhow::anyhow!("the style stays"));
            }
            Ok(())
        }
        fn set_topmost(&self, _hwnd: Hwnd, _topmost: bool) -> Result<()> {
            Ok(())
        }
        fn set_cursor_position(&self, x: i32, y: i32) -> Result<()> {
            *self.cursor.lock().unwrap() = (x, y);
            Ok(())
        }
    }

    fn window(hwnd: isize, title: &str) -> WindowInfo {
        WindowInfo {
            title: title.into(),
            class: "Chrome_WidgetWin_1".into(),
            exe: "Editor.exe".into(),
            style: style::WS_VISIBLE | style::WS_CAPTION,
            rect: Rect::new(0, 0, 800, 600),
            frame: Rect::new(0, 0, 800, 600),
            visible: true,
            monitor: Some(MonitorId(1)),
            ..WindowInfo::placeholder(Hwnd(hwnd))
        }
    }

    /// Serialises the tests that drive game mode.
    ///
    /// The hotkey gate is ONE process-wide atomic (`events::hotkey::GATE`),
    /// deliberately, so that `set-hotkeys disable` is in force by the time it
    /// answers. Tests run in parallel inside one process, so two of them
    /// entering and leaving game mode at the same time read each other's gate
    /// and fail in ways that have nothing to do with what they assert.
    fn game_mode_guard() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn manager(windows: Vec<WindowInfo>) -> (WindowManager, Arc<FakePlatform>) {
        manager_on(windows, vec![main_screen()])
    }

    /// Cloaks or uncloaks `hwnd` on the fake desktop, the way something other
    /// than Mochi does before Windows reports it.
    fn set_fake_cloaked(platform: &FakePlatform, hwnd: Hwnd, cloaked: bool) {
        for w in platform.windows.lock().unwrap().iter_mut() {
            if w.hwnd == hwnd {
                w.cloaked = cloaked;
            }
        }
    }

    /// A manager that starts with `hwnd` holding the foreground, the way a
    /// desktop looks when the user was last working in that window.
    ///
    /// Startup points the model at whatever `Platform::foreground_window`
    /// reports, and the fake answers that with the FIRST window it was given.
    /// A test about the focus has to name the window it starts on rather than
    /// lean on the order the windows happened to be adopted in.
    fn manager_focused_on(
        windows: Vec<WindowInfo>,
        hwnd: Hwnd,
    ) -> (WindowManager, Arc<FakePlatform>) {
        let (mut wm, platform) = manager(windows);
        wm.on_window_event(WindowEventKind::Foreground, hwnd);
        (wm, platform)
    }

    /// [`manager_focused_on`] over several screens.
    fn manager_on_focused_on(
        windows: Vec<WindowInfo>,
        monitors: Vec<MonitorInfo>,
        hwnd: Hwnd,
    ) -> (WindowManager, Arc<FakePlatform>) {
        let (mut wm, platform) = manager_on(windows, monitors);
        wm.on_window_event(WindowEventKind::Foreground, hwnd);
        (wm, platform)
    }

    /// A manager over a chosen set of screens.
    fn manager_on(
        windows: Vec<WindowInfo>,
        monitors: Vec<MonitorInfo>,
    ) -> (WindowManager, Arc<FakePlatform>) {
        manager_over(Arc::new(FakePlatform::with_monitors(windows, monitors)))
    }

    /// A manager over a fake desktop a test has set up beforehand, for what
    /// has to be true from the moment the windows are first adopted.
    fn manager_over(platform: Arc<FakePlatform>) -> (WindowManager, Arc<FakePlatform>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut session = State::new(PathBuf::from(r"C: owhere\mochi.json"), true);
        session.settings = Settings::default();
        let wm = WindowManager::new(Arc::clone(&platform) as Arc<dyn Platform>, tx, rx, session)
            .unwrap();
        (wm, platform)
    }

    #[test]
    fn startup_puts_every_window_into_the_model_and_tiles_it() {
        let (wm, platform) = manager(vec![window(1, "Editor"), window(2, "Browser")]);
        assert_eq!(wm.state().monitors().len(), 1);
        assert_eq!(wm.state().all_window_ids().count(), 2);
        assert_eq!(wm.state().workspace(0, 0).unwrap().containers().len(), 2);

        // Two windows, side by side inside the work area minus the padding.
        let placed = platform.last_placements();
        assert_eq!(placed.len(), 2);
        assert!(placed.iter().all(|(_, rect)| rect.width() > 0));
        assert!(!placed[0].1.intersects(&placed[1].1), "{placed:?}");
    }

    #[test]
    fn the_monitor_ring_carries_the_platform_facts() {
        let (wm, _) = manager(vec![]);
        let monitor = wm.state().monitors().get(0).unwrap();
        assert_eq!(monitor.id, 1);
        assert_eq!(monitor.name, "DISPLAY1");
        assert_eq!(monitor.device, r"\\.\DISPLAY1");
        assert_eq!(monitor.device_id, "Fake");
        assert_eq!(monitor.dpi, 144);
        assert_eq!(monitor.work_area, Rect::new(0, 0, 3840, 2112));
    }

    #[test]
    fn a_tool_window_is_only_managed_when_its_class_was_named() {
        let mut tool = window(3, "MochiTest 1");
        tool.class = "MochiTestWindow".into();
        tool.ex_style = crate::platform::types::ex_style::WS_EX_TOOLWINDOW;

        let (wm, _) = manager(vec![tool.clone()]);
        assert_eq!(wm.state().all_window_ids().count(), 0, "left alone");

        let platform = Arc::new(FakePlatform::new(vec![tool]));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut session = State::new(PathBuf::from(r"C: owhere\mochi.json"), true);
        session.manage_classes = vec!["MochiTestWindow".into()];
        let wm = WindowManager::new(platform, tx, rx, session).unwrap();
        assert_eq!(wm.state().all_window_ids().count(), 1, "managed by class");
    }

    #[test]
    fn manage_class_ignores_every_other_window_on_the_desktop() {
        let mut tool = window(3, "MochiTest 1");
        tool.class = "MochiTestWindow".into();
        tool.ex_style = crate::platform::types::ex_style::WS_EX_TOOLWINDOW;

        let platform = Arc::new(FakePlatform::new(vec![
            window(1, "The user's editor"),
            tool,
            window(2, "The user's browser"),
        ]));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut session = State::new(PathBuf::from(r"C: owhere\mochi.json"), true);
        session.manage_classes = vec!["MochiTestWindow".into()];
        let wm = WindowManager::new(platform, tx, rx, session).unwrap();

        assert_eq!(
            wm.state().all_window_ids().collect::<Vec<_>>(),
            vec![WindowId(3)],
            "only the test window was taken"
        );
    }

    #[test]
    fn the_whkdrc_commands_all_reach_the_model() {
        let (mut wm, _) = manager(vec![window(1, "One"), window(2, "Two"), window(3, "Three")]);

        for command in [
            Command::Focus {
                direction: mochi_client::Direction::Left,
            },
            Command::Move {
                direction: mochi_client::Direction::Right,
            },
            Command::ResizeAxis {
                axis: mochi_client::Axis::Horizontal,
                sizing: mochi_client::Sizing::Increase,
            },
            Command::Promote,
            Command::ToggleFloat,
            Command::ToggleFloat,
            Command::ToggleMonocle,
            Command::ToggleMonocle,
            Command::ToggleMaximize,
            Command::ToggleMaximize,
            Command::CycleLayout {
                direction: mochi_client::CycleDirection::Next,
            },
            Command::FlipLayout {
                axis: mochi_client::Axis::Horizontal,
            },
            Command::ChangeLayout {
                layout: mochi_client::Layout::Bsp,
            },
            Command::FocusWorkspace { index: 1 },
            Command::MoveToWorkspace { index: 2 },
            Command::FocusLastWorkspace,
            Command::CycleWorkspace {
                direction: mochi_client::CycleDirection::Next,
            },
            Command::FocusWorkspace { index: 0 },
            Command::Retile,
            Command::TogglePause,
            Command::TogglePause,
            Command::Minimize,
            Command::Close,
        ] {
            let name = command.name();
            let (response, flow) = wm.handle_command(command);
            assert_eq!(flow, Flow::Continue);
            assert!(
                response.is_ok(),
                "{name}: {}",
                response.error_message().unwrap_or_default()
            );
        }
    }

    #[test]
    fn a_fresh_start_focuses_the_screen_the_user_is_actually_on() {
        // Startup cached the foreground handle in the daemon and told the
        // MODEL nothing, so the model sat on the first monitor's first
        // workspace however the desktop actually looked. Until the user
        // happened to click something, every command that works from the focus
        // acted on whichever screen enumerated first - and on a desk where
        // that screen is a portrait panel with nothing on it, a focus or move
        // binding pressed straight after a start did nothing at all.
        let mut over_there = window(7, "On the portrait screen");
        over_there.monitor = Some(MonitorId(2));
        let (wm, _) = manager_on(
            vec![over_there, window(1, "Editor")],
            vec![main_screen(), portrait_screen()],
        );

        assert_eq!(wm.foreground, Some(Hwnd(7)), "the fake reports this one");
        assert_eq!(
            wm.state().focused_monitor_idx(),
            1,
            "the model is looking at a different screen than the user is"
        );
        assert_eq!(
            wm.state().focused_window_id(),
            Some(WindowId(7)),
            "the model and the desktop disagree about what is focused"
        );
    }

    #[test]
    fn focus_moves_between_the_tiles() {
        let (mut wm, _) = manager_focused_on(vec![window(1, "One"), window(2, "Two")], Hwnd(2));
        assert_eq!(wm.state().focused_window_id(), Some(WindowId(2)));

        wm.handle_command(Command::Focus {
            direction: mochi_client::Direction::Left,
        });
        assert_eq!(wm.state().focused_window_id(), Some(WindowId(1)));

        wm.handle_command(Command::Focus {
            direction: mochi_client::Direction::Right,
        });
        assert_eq!(wm.state().focused_window_id(), Some(WindowId(2)));
    }

    /// The window in each container of the first workspace, in ring order.
    fn ring_order(wm: &WindowManager) -> Vec<Option<WindowId>> {
        wm.state()
            .workspace(0, 0)
            .unwrap()
            .containers()
            .iter()
            .map(mochi_core::model::Container::focused_window_id)
            .collect()
    }

    #[test]
    fn cycle_focus_walks_the_container_ring_by_position() {
        // The point of this one next to `focus`: it never has to decide what
        // is to the left, so it works the same on every layout.
        let (mut wm, _) = manager_focused_on(
            vec![window(1, "One"), window(2, "Two"), window(3, "Three")],
            Hwnd(3),
        );
        assert_eq!(wm.state().focused_window_id(), Some(WindowId(3)));

        assert_eq!(
            wm.handle_command(Command::CycleFocus {
                direction: mochi_client::CycleDirection::Next,
            })
            .0,
            Response::Ok
        );
        assert_eq!(
            wm.state().focused_window_id(),
            Some(WindowId(1)),
            "the ring wraps"
        );

        wm.handle_command(Command::CycleFocus {
            direction: mochi_client::CycleDirection::Previous,
        });
        assert_eq!(wm.state().focused_window_id(), Some(WindowId(3)));
        assert_eq!(
            ring_order(&wm),
            vec![Some(WindowId(1)), Some(WindowId(2)), Some(WindowId(3))],
            "focus alone moved nothing"
        );
    }

    #[test]
    fn cycle_move_swaps_the_focused_window_along_the_ring() {
        let (mut wm, _) = manager_focused_on(
            vec![window(1, "One"), window(2, "Two"), window(3, "Three")],
            Hwnd(3),
        );
        assert_eq!(wm.state().focused_window_id(), Some(WindowId(3)));

        assert_eq!(
            wm.handle_command(Command::CycleMove {
                direction: mochi_client::CycleDirection::Next,
            })
            .0,
            Response::Ok
        );
        assert_eq!(
            ring_order(&wm),
            vec![Some(WindowId(3)), Some(WindowId(2)), Some(WindowId(1))],
            "the wrap swapped the last container with the first"
        );
        assert_eq!(
            wm.state().focused_window_id(),
            Some(WindowId(3)),
            "the focus travelled with the window"
        );
    }

    #[test]
    fn promote_focus_focuses_the_front_of_the_ring_without_moving_anything() {
        let (mut wm, _) = manager_focused_on(
            vec![window(1, "One"), window(2, "Two"), window(3, "Three")],
            Hwnd(3),
        );
        let before = ring_order(&wm);
        assert_eq!(wm.state().focused_window_id(), Some(WindowId(3)));

        assert_eq!(wm.handle_command(Command::PromoteFocus).0, Response::Ok);
        assert_eq!(wm.state().focused_window_id(), Some(WindowId(1)));
        assert_eq!(
            ring_order(&wm),
            before,
            "promote-focus is the half of promote that moves no window"
        );
    }

    #[test]
    fn toggle_tiling_stops_arranging_a_workspace_without_unmanaging_anything() {
        let (mut wm, _) = manager(vec![window(1, "One"), window(2, "Two")]);
        assert!(wm.state().workspace(0, 0).unwrap().tile);

        assert_eq!(wm.handle_command(Command::ToggleTiling).0, Response::Ok);
        assert!(!wm.state().workspace(0, 0).unwrap().tile);
        assert!(
            wm.state()
                .workspace(0, 0)
                .unwrap()
                .latest_layout()
                .is_empty(),
            "an untiled workspace lays nothing out"
        );
        assert_eq!(
            wm.state().all_window_ids().count(),
            2,
            "this is not unmanage: both windows are still Mochi's"
        );

        wm.handle_command(Command::ToggleTiling);
        assert!(wm.state().workspace(0, 0).unwrap().tile);
        assert_eq!(wm.state().workspace(0, 0).unwrap().latest_layout().len(), 2);
    }

    #[test]
    fn send_to_workspace_moves_the_window_and_leaves_the_focus_behind() {
        let (mut wm, _) = manager_focused_on(vec![window(1, "One"), window(2, "Two")], Hwnd(2));
        assert_eq!(wm.state().focused_window_id(), Some(WindowId(2)));

        assert_eq!(
            wm.handle_command(Command::SendToWorkspace { index: 1 }).0,
            Response::Ok
        );
        assert_eq!(wm.state().locate_window(WindowId(2)), Some((0, 1)));
        assert_eq!(
            wm.state().focused_indices().unwrap(),
            (0, 0),
            "send is move-to-workspace without the following"
        );
        assert_eq!(wm.state().workspace(0, 0).unwrap().containers().len(), 1);
        assert_eq!(wm.state().focused_window_id(), Some(WindowId(1)));

        // The contrast, on the very next command: `move-to-workspace` follows.
        wm.handle_command(Command::MoveToWorkspace { index: 2 });
        assert_eq!(wm.state().focused_indices().unwrap(), (0, 2));
    }

    #[test]
    fn send_to_monitor_moves_the_window_and_leaves_the_focus_behind() {
        let (mut wm, _) = manager_on_focused_on(
            vec![window(1, "One"), window(2, "Two")],
            vec![main_screen(), portrait_screen()],
            Hwnd(2),
        );
        assert_eq!(wm.state().focused_window_id(), Some(WindowId(2)));

        assert_eq!(
            wm.handle_command(Command::SendToMonitor { index: 1 }).0,
            Response::Ok
        );
        assert_eq!(wm.state().locate_window(WindowId(2)), Some((1, 0)));
        assert_eq!(
            wm.state().focused_monitor_idx(),
            0,
            "send is move-to-monitor without the following"
        );
        assert_eq!(wm.state().workspace(0, 0).unwrap().containers().len(), 1);
        assert_eq!(wm.state().workspace(1, 0).unwrap().containers().len(), 1);
    }

    #[test]
    fn resize_edge_moves_the_edge_it_was_given_and_no_other() {
        let (mut wm, _) = manager_focused_on(vec![window(1, "One"), window(2, "Two")], Hwnd(2));
        // The focused window is the right hand tile, so its right edge is the
        // edge of the screen and there is nothing on that side to push.
        let before = wm.state().rect_for_window(WindowId(2)).unwrap();

        assert_eq!(
            wm.handle_command(Command::ResizeEdge {
                direction: mochi_client::Direction::Right,
                sizing: mochi_client::Sizing::Increase,
            })
            .0,
            Response::Ok
        );
        assert_eq!(
            wm.state().rect_for_window(WindowId(2)),
            Some(before),
            "resize-axis would have moved the other edge instead"
        );

        wm.handle_command(Command::ResizeEdge {
            direction: mochi_client::Direction::Left,
            sizing: mochi_client::Sizing::Increase,
        });
        let after = wm.state().rect_for_window(WindowId(2)).unwrap();
        assert!(after.left < before.left, "{after:?} against {before:?}");
        assert_eq!(after.right, before.right, "the far edge stayed put");
        assert_eq!(after.top, before.top);
        assert_eq!(after.bottom, before.bottom);
    }

    #[test]
    fn toggle_float_override_floats_the_next_window_to_appear() {
        let (mut wm, platform) = manager(vec![window(1, "One")]);
        assert!(!wm.state().float_override);

        assert_eq!(
            wm.handle_command(Command::ToggleFloatOverride).0,
            Response::Ok
        );
        assert!(wm.state().float_override);

        platform.windows.lock().unwrap().push(window(2, "Two"));
        wm.on_window_event(WindowEventKind::Created, Hwnd(2));
        assert_eq!(
            wm.state().workspace(0, 0).unwrap().floating_windows().len(),
            1,
            "the new window was tiled anyway"
        );
        assert_eq!(
            wm.state().workspace(0, 0).unwrap().containers().len(),
            1,
            "the window that was already tiled was disturbed"
        );

        wm.handle_command(Command::ToggleFloatOverride);
        assert!(!wm.state().float_override);
        platform.windows.lock().unwrap().push(window(3, "Three"));
        wm.on_window_event(WindowEventKind::Created, Hwnd(3));
        assert_eq!(
            wm.state().workspace(0, 0).unwrap().containers().len(),
            2,
            "new windows are tiled again"
        );
        assert_eq!(
            wm.state().workspace(0, 0).unwrap().floating_windows().len(),
            1,
            "the one that floated was pulled back into the layout"
        );
    }

    /// The last pass the borders were told about.
    fn last_drawn(wm: &WindowManager) -> crate::visuals::VisualsTargets {
        wm.visuals
            .drawn
            .last()
            .cloned()
            .expect("the borders were never drawn")
    }

    #[test]
    fn a_click_on_another_tile_moves_the_focused_border_onto_it() {
        use mochi_render::BorderKind;

        // A click hands the foreground over and Mochi hears about it after
        // the fact. Nothing is retiled, shown or hidden, so once the focus
        // Windows already made is taken out the change set is empty, and the
        // borders were never told: the focused one stayed on the window the
        // user had just left.
        let (mut wm, _platform) =
            manager_focused_on(vec![window(1, "one"), window(2, "two")], Hwnd(1));
        wm.visuals.drawn.clear();

        wm.on_window_event(WindowEventKind::Foreground, Hwnd(2));

        let drawn = last_drawn(&wm);
        assert_eq!(
            drawn.focused,
            Some(Hwnd(2)),
            "the focused border stayed behind"
        );
        let kind_of = |hwnd: Hwnd| drawn.tiled.iter().find(|e| e.0 == hwnd).map(|e| e.2);
        assert_eq!(kind_of(Hwnd(2)), Some(BorderKind::Single));
        assert_eq!(kind_of(Hwnd(1)), Some(BorderKind::Unfocused));
    }

    #[test]
    fn a_floating_window_that_moves_takes_its_border_along() {
        // Floating borders are drawn on the window's own frame, read when the
        // borders are drawn. A drag ends before any layout for a floating
        // window, and an application moving itself raises only location
        // changes, so the border was left where the window used to be.
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "one"), window(2, "two")], Hwnd(2));
        assert!(wm.handle_command(Command::ToggleFloat).0.is_ok());
        assert_eq!(last_drawn(&wm).focused, Some(Hwnd(2)));

        let moved = Rect::new(300, 200, 1100, 800);
        platform.moves_by_itself(Hwnd(2), moved);
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(2));

        assert_eq!(
            wm.visuals.followed,
            vec![(Hwnd(2), moved)],
            "the border did not follow the floating window"
        );
    }

    #[test]
    fn a_tile_that_is_pushed_around_keeps_its_border_on_the_tile() {
        // The other half of the rule: a tiled window's border marks its tile,
        // which only a layout moves, and the drop snaps the window back.
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "one"), window(2, "two")], Hwnd(1));

        platform.moves_by_itself(Hwnd(1), Rect::new(5, 5, 400, 300));
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));

        assert!(
            wm.visuals.followed.is_empty(),
            "a tile's border was moved off its tile: {:?}",
            wm.visuals.followed
        );
    }

    #[test]
    fn a_hidden_window_is_put_back_before_it_is_ever_let_go_of() {
        // The worst thing this daemon can do is forget a window it is hiding.
        // Every reason to unmanage can arrive while a workspace is off screen:
        // the user minimizes something, a virtual desktop switch cloaks it, a
        // rule changes under it. Dropping the record without uncloaking leaves
        // the window invisible, out of the model and out of the restore
        // record at once, and nothing that is left knows it exists.
        let (mut wm, platform) = manager(vec![window(1, "One"), window(2, "Two")]);

        // Put both off screen, the way a workspace switch does.
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        assert_eq!(wm.hidden().lock().unwrap().len(), 2, "both are hidden");
        platform.cloaks.lock().unwrap().clear();

        // Now something else takes one of them away while it is still hidden.
        wm.unmanage(Hwnd(1), "minimized");

        let uncloaked: Vec<_> = platform
            .cloaks
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, on)| !*on)
            .map(|(h, _)| *h)
            .collect();
        assert!(
            uncloaked.contains(&Hwnd(1)),
            "the window was forgotten while still cloaked, so nothing can \
             bring it back: not the model, not the restore record, not the \
             next start"
        );
        assert!(
            !wm.hidden().lock().unwrap().contains(Hwnd(1)),
            "it was uncloaked but the record still claims to owe it back"
        );
        assert_eq!(
            wm.hidden().lock().unwrap().len(),
            1,
            "the other hidden window was disturbed"
        );
    }

    #[test]
    fn a_window_that_is_gone_is_not_chased_with_an_uncloak() {
        // A destroyed window is the one case where there is nothing to put
        // back, and asking the platform would only fail loudly.
        let (mut wm, platform) = manager(vec![window(1, "One"), window(2, "Two")]);
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        platform.cloaks.lock().unwrap().clear();
        platform
            .windows
            .lock()
            .unwrap()
            .retain(|w| w.hwnd != Hwnd(1));

        wm.unmanage(Hwnd(1), "destroyed");

        assert!(
            platform.cloaks.lock().unwrap().is_empty(),
            "a dead window was chased with an uncloak"
        );
        assert!(!wm.hidden().lock().unwrap().contains(Hwnd(1)));
    }

    #[test]
    fn a_destroyed_window_leaves_the_record_when_it_was_not_managed() {
        // Carried over from an earlier session: hidden by Mochi, not in the model.
        let (mut wm, platform) = manager(vec![window(1, "One")]);
        wm.hidden()
            .lock()
            .unwrap()
            .adopt(vec![crate::recover::Entry {
                hwnd: 50,
                pid: 7,
                class: "Old".into(),
                behaviour: Some(HidingBehaviour::Hide),
                faded: false,
            }]);

        wm.on_window_event(WindowEventKind::Destroyed, Hwnd(50));
        assert!(
            !wm.hidden().lock().unwrap().contains(Hwnd(50)),
            "a closed window stayed in the record"
        );

        // Windows hands the handle to a hidden window of another program.
        let mut stranger = window(50, "Stranger");
        stranger.visible = false;
        stranger.style = style::WS_CAPTION;
        platform.windows.lock().unwrap().push(stranger);
        restore(&*platform, &wm.hidden());
        let shows = platform.shows.lock().unwrap().clone();
        assert!(
            !shows.iter().any(|(hwnd, _)| *hwnd == Hwnd(50)),
            "stop showed a window Mochi never hid: {shows:?}"
        );
    }

    #[test]
    fn stop_leaves_alone_a_handle_that_belongs_to_another_window_now() {
        let (wm, platform) = manager(vec![window(1, "One")]);
        let mut stranger = window(50, "Stranger");
        stranger.pid = 99;
        stranger.class = "Other".into();
        stranger.visible = false;
        stranger.style = style::WS_CAPTION;
        platform.windows.lock().unwrap().push(stranger);
        {
            let hidden = wm.hidden();
            let mut list = hidden.lock().unwrap();
            list.identify(Hwnd(50), 7, "Old");
            list.hide(Hwnd(50), HidingBehaviour::Hide);
            list.fade(Hwnd(50));
        }

        restore(&*platform, &wm.hidden());

        let shows = platform.shows.lock().unwrap().clone();
        assert!(
            !shows.iter().any(|(hwnd, _)| *hwnd == Hwnd(50)),
            "stop showed a window Mochi never hid: {shows:?}"
        );
        assert!(wm.hidden().lock().unwrap().is_empty());
    }

    #[test]
    fn a_dry_run_never_touches_the_real_off_screen_record() {
        // There is one record per user and the running daemon owns it. A dry
        // run cloaks nothing, so it has nothing to put there, and every test in
        // this module builds its manager this way: while this pointed at the
        // real path, running the suite overwrote a live daemon's record with
        // fake handles, leaving the windows it had genuinely cloaked with
        // nothing on disk to bring them back.
        let (mut wm, _) = manager(vec![window(1, "One"), window(2, "Two")]);
        assert!(
            wm.hidden().lock().unwrap().record.is_none(),
            "a dry run is mirroring to the record the real daemon owns"
        );

        // Still true once something has actually been hidden.
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        assert_eq!(wm.hidden().lock().unwrap().len(), 2, "it did hide them");
        assert!(
            wm.hidden().lock().unwrap().record.is_none(),
            "hiding a window gave the dry run a record to write"
        );
    }

    #[test]
    fn a_workspace_switch_cloaks_and_uncloaks_exactly_what_it_should() {
        let (mut wm, platform) = manager(vec![window(1, "One"), window(2, "Two")]);
        platform.cloaks.lock().unwrap().clear();

        wm.handle_command(Command::FocusWorkspace { index: 1 });
        let cloaked: Vec<_> = platform
            .cloaks
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, on)| *on)
            .map(|(h, _)| *h)
            .collect();
        assert_eq!(cloaked.len(), 2, "both windows went off screen");
        assert_eq!(wm.hidden().lock().unwrap().len(), 2);

        wm.handle_command(Command::FocusWorkspace { index: 0 });
        let uncloaked: Vec<_> = platform
            .cloaks
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, on)| !*on)
            .map(|(h, _)| *h)
            .collect();
        assert_eq!(uncloaked.len(), 2, "both came back");
        assert!(wm.hidden().lock().unwrap().is_empty());
    }

    #[test]
    fn mochi_ignores_the_cloak_events_its_own_workspace_switch_produces() {
        let (mut wm, _) = manager(vec![window(1, "One"), window(2, "Two")]);
        wm.handle_command(Command::FocusWorkspace { index: 1 });

        wm.on_window_event(WindowEventKind::Cloaked, Hwnd(1));
        wm.on_window_event(WindowEventKind::Cloaked, Hwnd(2));
        assert_eq!(
            wm.state().all_window_ids().count(),
            2,
            "a workspace switch must not unmanage anything"
        );
    }

    #[test]
    fn a_window_cloaked_by_something_else_leaves_the_model() {
        let (mut wm, platform) = manager(vec![window(1, "One"), window(2, "Two")]);
        set_fake_cloaked(&platform, Hwnd(2), true);
        wm.on_window_event(WindowEventKind::Cloaked, Hwnd(2));
        assert_eq!(wm.state().all_window_ids().count(), 1);
    }

    #[test]
    fn a_destroyed_window_leaves_the_model_and_the_rest_retiles() {
        let (mut wm, platform) = manager(vec![window(1, "One"), window(2, "Two")]);
        wm.on_window_event(WindowEventKind::Destroyed, Hwnd(2));
        assert_eq!(wm.state().all_window_ids().count(), 1);

        let placed = platform.last_placements();
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].0, Hwnd(1));
        assert_eq!(
            Some(placed[0].1),
            wm.state().rect_for_window(WindowId(1)),
            "the survivor was moved to the rectangle the model gave it"
        );
        let work_area = wm.state().work_area_for(0, 0).unwrap();
        assert!(work_area.contains_rect(&placed[0].1), "{placed:?}");
    }

    #[test]
    fn minimize_drops_the_window_and_restoring_it_brings_it_back() {
        let (mut wm, _) = manager(vec![window(1, "One"), window(2, "Two")]);
        wm.on_window_event(WindowEventKind::MinimizeStart, Hwnd(2));
        assert_eq!(wm.state().all_window_ids().count(), 1);

        wm.on_window_event(WindowEventKind::MinimizeEnd, Hwnd(2));
        assert_eq!(wm.state().all_window_ids().count(), 2);
    }

    #[test]
    fn a_minimized_window_stays_down_whatever_it_reports_until_it_is_restored() {
        let (mut wm, platform) = manager(vec![window(1, "One"), window(2, "Two")]);
        platform.windows.lock().unwrap()[1].minimized = true;
        wm.on_window_event(WindowEventKind::MinimizeStart, Hwnd(2));
        assert!(!wm.state().is_managed(WindowId(2)));
        platform.history.lock().unwrap().clear();

        // A page with a clock in its title renames its window every second,
        // and a player renames its window on every song.
        platform.windows.lock().unwrap()[1].title = "Two, renamed".into();
        for kind in [
            WindowEventKind::NameChange,
            WindowEventKind::Shown,
            WindowEventKind::Uncloaked,
            WindowEventKind::Foreground,
        ] {
            wm.on_window_event(kind, Hwnd(2));
            assert!(
                !wm.state().is_managed(WindowId(2)),
                "{} took a minimized window back into the layout",
                kind.as_str()
            );
        }
        assert!(
            !platform
                .history
                .lock()
                .unwrap()
                .iter()
                .any(|(hwnd, _)| *hwnd == Hwnd(2)),
            "a minimized window was laid out, which restores it"
        );

        platform.windows.lock().unwrap()[1].minimized = false;
        wm.on_window_event(WindowEventKind::MinimizeEnd, Hwnd(2));
        assert!(wm.state().is_managed(WindowId(2)));
    }

    #[test]
    fn a_window_back_without_its_restore_event_leaves_again_on_the_next_minimize() {
        let (mut wm, platform) = manager(vec![window(1, "One"), window(2, "Two")]);
        platform.windows.lock().unwrap()[1].minimized = true;
        wm.on_window_event(WindowEventKind::MinimizeStart, Hwnd(2));
        assert!(!wm.state().is_managed(WindowId(2)));

        // The restore event never arrives; the window is only shown again.
        platform.windows.lock().unwrap()[1].minimized = false;
        wm.on_window_event(WindowEventKind::Shown, Hwnd(2));
        assert!(
            wm.state().is_managed(WindowId(2)),
            "the shown window came back in"
        );

        platform.windows.lock().unwrap()[1].minimized = true;
        wm.on_window_event(WindowEventKind::MinimizeStart, Hwnd(2));
        assert!(
            !wm.state().is_managed(WindowId(2)),
            "the user's second minimize was taken for Mochi's own and the window kept its tile"
        );
    }

    #[test]
    fn a_window_that_only_gets_its_title_later_is_managed_on_the_name_change() {
        let mut late = window(3, "");
        late.title = String::new();
        let (mut wm, platform) = manager(vec![late]);
        assert_eq!(
            wm.state().all_window_ids().count(),
            0,
            "no title, no window"
        );

        platform.windows.lock().unwrap()[0].title = "Now I have one".into();
        wm.on_window_event(WindowEventKind::NameChange, Hwnd(3));
        assert_eq!(wm.state().all_window_ids().count(), 1);
        assert_eq!(
            wm.state().window(WindowId(3)).unwrap().title,
            "Now I have one"
        );
    }

    #[test]
    fn the_state_document_comes_from_the_model() {
        let (mut wm, _) = manager(vec![window(1, "Editor")]);
        match wm.handle_command(Command::State).0 {
            Response::State { state } => {
                assert_eq!(
                    state["monitors"][0]["workspaces"][0]["containers"][0]["windows"][0]["title"],
                    "Editor"
                );
                assert_eq!(state["window_count"], 1);
                assert_eq!(state["paused"], false);
            }
            other => panic!("unexpected response: {other:?}"),
        }
    }

    #[test]
    fn every_query_target_is_answered() {
        let (mut wm, _) = manager(vec![window(1, "Editor")]);
        for (target, expected) in [
            (QueryTarget::MonitorCount, serde_json::json!(1)),
            (QueryTarget::WindowCount, serde_json::json!(1)),
            (QueryTarget::Paused, serde_json::json!(false)),
            (QueryTarget::DryRun, serde_json::json!(true)),
            (QueryTarget::FocusedMonitorIndex, serde_json::json!(0)),
            (QueryTarget::FocusedWorkspaceIndex, serde_json::json!(0)),
            (QueryTarget::FocusedContainerIndex, serde_json::json!(0)),
            (QueryTarget::FocusedWindowIndex, serde_json::json!(0)),
            (QueryTarget::FocusedWorkspaceName, serde_json::json!("1")),
        ] {
            match wm.handle_command(Command::Query { target }).0 {
                Response::Query { answer } => assert_eq!(answer, expected, "for {target}"),
                other => panic!("unexpected response for {target}: {other:?}"),
            }
        }
    }

    #[test]
    fn the_focused_window_index_in_monocle_is_the_monocled_one() {
        let index = |wm: &mut WindowManager| {
            wm.handle_command(Command::Query {
                target: QueryTarget::FocusedWindowIndex,
            })
            .0
        };

        let (mut wm, _) = manager(vec![window(1, "Editor"), window(2, "Notes")]);
        wm.handle_command(Command::StackAll);
        wm.handle_command(Command::FocusStackWindow { index: 0 });
        wm.handle_command(Command::ToggleMonocle);
        assert!(wm.state().focused_workspace().unwrap().is_monocle());
        let answer = serde_json::json!(0);
        assert_eq!(index(&mut wm), Response::Query { answer });
        wm.handle_command(Command::ToggleMonocle);
        wm.handle_command(Command::FocusStackWindow { index: 1 });
        wm.handle_command(Command::ToggleMonocle);
        assert!(wm.state().focused_workspace().unwrap().is_monocle());
        let answer = serde_json::json!(1);
        assert_eq!(index(&mut wm), Response::Query { answer });

        let (mut wm, _) = manager(vec![window(1, "Editor")]);
        wm.handle_command(Command::ToggleMonocle);
        let answer = serde_json::json!(0);
        assert_eq!(index(&mut wm), Response::Query { answer });
    }

    #[test]
    fn a_tile_left_in_the_ring_does_not_answer_for_the_monocled_window() {
        let (mut wm, _) = manager_focused_on(
            vec![window(1, "Editor"), window(2, "Notes"), window(3, "Mail")],
            Hwnd(2),
        );
        wm.handle_command(Command::Stack {
            direction: mochi_client::Direction::Left,
        });
        wm.handle_command(Command::ToggleMonocle);
        assert_eq!(wm.state().focused_window_id(), Some(WindowId(2)));
        assert_eq!(ring_order(&wm), vec![Some(WindowId(3))]);
        let (response, _) = wm.handle_command(Command::Query {
            target: QueryTarget::FocusedWindowIndex,
        });
        let answer = serde_json::json!(1);
        assert_eq!(response, Response::Query { answer });
    }

    #[test]
    fn stop_ends_the_loop_and_answers_ok() {
        let (mut wm, _) = manager(vec![]);
        let (response, flow) = wm.handle_command(Command::Stop);
        assert_eq!(response, Response::Ok);
        assert_eq!(flow, Flow::Stop);
    }

    #[test]
    fn a_command_behind_the_stop_hears_at_once_that_mochi_is_going() {
        use std::sync::mpsc::RecvTimeoutError;
        use std::time::Duration;

        let (mut wm, _) = manager(vec![]);
        let tx = wm.sender();
        let (stop, stopped) = crate::events::Reply::channel();
        tx.send(Event::command(Command::Stop, stop)).unwrap();
        let (late, answer) = crate::events::Reply::channel();
        tx.send(Event::command(Command::Retile, late)).unwrap();

        wm.run().unwrap();

        assert_eq!(
            stopped.recv_timeout(Duration::from_secs(1)),
            Ok(Response::Ok)
        );
        assert_eq!(
            answer.recv_timeout(Duration::from_secs(1)),
            Err(RecvTimeoutError::Disconnected),
            "a command queued behind the stop was left waiting for an answer"
        );
        let (after, _) = crate::events::Reply::channel();
        assert!(
            tx.send(Event::command(Command::Retile, after)).is_err(),
            "the ended loop still takes commands nobody will answer"
        );
    }

    #[test]
    fn a_paused_manager_moves_nothing() {
        let (mut wm, platform) = manager(vec![window(1, "One"), window(2, "Two")]);
        wm.handle_command(Command::TogglePause);
        assert!(wm.state().is_paused);

        let before = platform.moves.load(Ordering::SeqCst);
        wm.handle_command(Command::Retile);
        wm.apply_layout(&[(Hwnd(1), Rect::new(0, 0, 100, 100))]);
        assert_eq!(platform.moves.load(Ordering::SeqCst), before);

        wm.handle_command(Command::TogglePause);
        assert!(
            platform.moves.load(Ordering::SeqCst) > before,
            "unpausing retiles"
        );
    }

    #[test]
    fn an_ignore_rule_added_at_runtime_unmanages_the_window() {
        let (mut wm, _) = manager(vec![window(1, "One"), window(2, "Two")]);
        let (response, _) = wm.handle_command(Command::IgnoreRule {
            identifier: mochi_client::RuleIdentifier::Exe,
            id: "Editor.exe".into(),
            matching_strategy: mochi_client::MatchingStrategy::Equals,
        });
        assert_eq!(response, Response::Ok);
        assert_eq!(wm.state().all_window_ids().count(), 0);
    }

    #[test]
    fn renaming_the_hotkey_file_to_mochis_own_name_does_not_unbind_the_keyboard() {
        let dir = std::env::temp_dir().join(format!("mochi-keyname-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let preferred = dir.join("hotkeys");
        let legacy = dir.join("whkdrc");
        let candidates = vec![preferred.clone(), legacy.clone()];

        // The state a migrated desktop starts in: only the borrowed name is
        // there, and that is what startup resolved to.
        std::fs::write(
            &legacy,
            "alt + h : focus left
",
        )
        .unwrap();
        assert_eq!(hotkey_file_now(&legacy, &candidates), legacy);

        // The user renames it to Mochi's own name. Before the fix the reload
        // re-read the path from startup, found nothing, and silently dropped
        // every binding, because a missing hotkey file is not an error.
        std::fs::rename(&legacy, &preferred).unwrap();
        assert_eq!(
            hotkey_file_now(&legacy, &candidates),
            preferred,
            "a reload after the rename would have read the file that is gone"
        );

        // With neither there, the path stays put so the watcher keeps waiting
        // on something rather than on nothing.
        std::fs::remove_file(&preferred).unwrap();
        assert_eq!(hotkey_file_now(&legacy, &candidates), legacy);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hotkey_path_that_was_named_is_never_second_guessed() {
        // `--hotkeys` names one file. Looking for another would quietly read a
        // file the user did not ask for.
        let named = std::path::PathBuf::from(r"D:\somewhere\keys");
        assert_eq!(hotkey_file_now(&named, &[]), named);
    }

    #[test]
    fn a_window_judged_as_the_frame_host_is_judged_again() {
        // A UWP window belongs to ApplicationFrameHost.exe until the
        // application inside it has made its own child window, which is what
        // the real process is read from. Asked too early there is no child yet,
        // so Calculator, Settings and the Store are all the same program: every
        // `exe` rule written for the real application misses, and an ignore
        // rule for it never fires. `manage` now schedules a second look, and
        // this is what that second look has to achieve.
        let mut frame = window(1, "Settings");
        frame.exe = crate::platform::FRAME_HOST.to_owned();
        frame.path = format!(r"C:\Windows\System32\{}", crate::platform::FRAME_HOST);

        let (mut wm, platform) = manager(vec![frame]);
        let (response, _) = wm.handle_command(Command::IgnoreRule {
            identifier: mochi_client::RuleIdentifier::Exe,
            id: "SystemSettings.exe".into(),
            matching_strategy: mochi_client::MatchingStrategy::Equals,
        });
        assert!(response.is_ok());
        assert!(
            wm.state().is_managed(WindowId(1)),
            "the frame host does not match the rule, so it is managed"
        );

        // The child window exists now, so the real identity can be read.
        {
            let mut windows = platform.windows.lock().unwrap();
            windows[0].exe = "SystemSettings.exe".to_owned();
            windows[0].path = r"C:\Windows\SystemSettings.exe".to_owned();
        }
        wm.on_window_event(WindowEventKind::NameChange, Hwnd(1));

        assert!(
            !wm.state().is_managed(WindowId(1)),
            "the window was never judged again, so the ignore rule written for \
             the real application could not fire"
        );
    }

    #[test]
    fn the_frame_host_is_recognised_whatever_its_case() {
        assert!(crate::platform::is_frame_host("ApplicationFrameHost.exe"));
        assert!(crate::platform::is_frame_host("applicationframehost.exe"));
        assert!(!crate::platform::is_frame_host("explorer.exe"));
        assert!(!crate::platform::is_frame_host(""));
    }

    #[test]
    fn a_rule_typed_at_the_keyboard_survives_a_reload() {
        // `Config::apply_to` assigns `state.rules` outright rather than writing
        // only what the file names, so every reload used to throw away whatever
        // a `mochic` command had added. Typing `mochic ignore-rule exe
        // backdrop64.exe equals` and then editing any unrelated key in
        // mochi.json silently lost the rule, and the application it was keeping
        // out was tiled again with nothing logged.
        let dir = std::env::temp_dir().join(format!("mochi-rule-reload-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let config = dir.join("mochi.json");
        std::fs::write(&config, r#"{ "default_workspace_padding": 10 }"#).expect("write");

        let platform = Arc::new(FakePlatform::new(vec![window(1, "Editor")]));
        let (tx, rx) = std::sync::mpsc::channel();
        let session = crate::state::State::new(config.clone(), true);
        let mut wm = WindowManager::new(platform, tx, rx, session).expect("a manager");

        let (response, _) = wm.handle_command(Command::IgnoreRule {
            identifier: mochi_client::RuleIdentifier::Exe,
            id: "backdrop64.exe".into(),
            matching_strategy: mochi_client::MatchingStrategy::Equals,
        });
        assert!(response.is_ok(), "the rule should be accepted");
        let before = wm.state().rules.own_ignore_rules.len();
        assert_eq!(before, 1, "the rule went into the user's own list");

        // The user edits something else entirely and saves.
        std::fs::write(&config, r#"{ "default_workspace_padding": 20 }"#).expect("rewrite");
        wm.reload_config().expect("the file parses");

        assert_eq!(
            wm.state().rules.own_ignore_rules.len(),
            before,
            "the reload threw away a rule the user typed"
        );
        assert_eq!(
            wm.state().default_workspace_padding,
            20,
            "and the file's own change should still have been applied"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reload_that_removes_the_toggle_does_not_trap_the_keyboard() {
        let _guard = game_mode_guard();
        // Game mode admits exactly one action. Save the hotkey file with the
        // toggle-game-mode line deleted, or with a typo on it, and every bound
        // key stays swallowed with nothing able to lift the suspension. The
        // file is reloaded the instant it is saved, so this is exactly the
        // moment somebody is editing their bindings.
        let dir = std::env::temp_dir().join(format!("mochi-gm-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let keys = dir.join("hotkeys");
        std::fs::write(
            &keys,
            "alt + g : toggle-game-mode
alt + h : focus left
",
        )
        .expect("write");

        let (mut wm, _) = manager(vec![window(1, "Editor")]);
        wm.start_hotkeys(keys.clone(), vec![keys.clone()]);
        wm.handle_command(Command::ToggleGameMode);
        assert!(wm.state().is_paused, "game mode is on");

        // The user edits the file and loses the toggle.
        std::fs::write(
            &keys,
            "alt + h : focus left
",
        )
        .expect("rewrite");
        wm.reload_hotkeys();

        assert!(
            !wm.state().is_paused,
            "game mode was left on with no binding able to turn it off"
        );

        // And a reload that KEEPS the toggle leaves game mode alone.
        std::fs::write(
            &keys,
            "alt + g : toggle-game-mode
alt + j : focus down
",
        )
        .expect("rewrite");
        wm.handle_command(Command::ToggleGameMode);
        assert!(wm.state().is_paused, "back into game mode");
        wm.reload_hotkeys();
        assert!(
            wm.state().is_paused,
            "a reload that kept the toggle should not have left game mode"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn asking_for_the_keyboard_during_game_mode_does_not_poison_the_memory() {
        let _guard = game_mode_guard();
        // The natural reaction to "my hotkeys are dead" is `set-hotkeys
        // enable`. That used to set the gate to All and leave the game-mode
        // memory armed and still saying All, so the NEXT press of the toggle
        // was read as ENTERING and overwrote the memory with the pause game
        // mode itself had set. From then on every round trip restored
        // `paused = true`: the keyboard came back, the desktop stayed untiled,
        // and the toggle could never unpause again.
        let (mut wm, _) = manager(vec![window(1, "Editor")]);
        wm.start_hotkeys(PathBuf::from("test"), Vec::new());
        assert!(!wm.state().is_paused, "not paused to begin with");

        wm.handle_command(Command::ToggleGameMode);
        assert!(wm.state().is_paused, "game mode pauses tiling");

        // The user asks for their keyboard back.
        wm.handle_command(Command::SetHotkeys {
            state: mochi_client::BooleanState::Enable,
        });
        assert!(
            !wm.state().is_paused,
            "asking for the keyboard should leave game mode, tiling and all"
        );

        // And a full round trip afterwards still ends up unpaused.
        wm.handle_command(Command::ToggleGameMode);
        assert!(wm.state().is_paused, "it enters again");
        wm.handle_command(Command::ToggleGameMode);
        assert!(
            !wm.state().is_paused,
            "the toggle could no longer unpause: the memory was poisoned"
        );
    }

    #[test]
    fn game_mode_gives_back_the_keyboard_and_the_pause_it_found() {
        let _guard = game_mode_guard();
        let (mut wm, _) = manager(vec![window(1, "Editor")]);
        wm.start_hotkeys(std::env::temp_dir().join("no-such-hotkeys"), Vec::new());

        // The user switched the keyboard off and paused tiling themselves.
        wm.handle_command(Command::SetHotkeys {
            state: mochi_client::BooleanState::Disable,
        });
        wm.handle_command(Command::TogglePause);
        assert!(wm.state().is_paused);

        wm.handle_command(Command::ToggleGameMode);
        wm.handle_command(Command::ToggleGameMode);

        // Leaving used to hand back every binding and resume tiling, neither of
        // which game mode had taken away. It also made game mode a back door
        // around `set-hotkeys disable`.
        assert_eq!(
            wm.hotkeys.as_ref().map(HotkeyDaemon::gate),
            Some(Gate::Off),
            "game mode re-armed a keyboard the user had switched off"
        );
        assert!(
            wm.state().is_paused,
            "game mode resumed a pause the user set themselves"
        );
    }

    #[test]
    fn a_dry_run_says_it_is_a_dry_run_when_asked_for_hotkeys() {
        let (mut wm, _) = manager(vec![window(1, "Editor")]);
        for command in [
            Command::SetHotkeys {
                state: mochi_client::BooleanState::Enable,
            },
            Command::ToggleGameMode,
        ] {
            let (response, _) = wm.handle_command(command);
            let message = response.error_message().unwrap_or_default().to_owned();
            assert!(message.contains("dry run"), "{message}");
            assert!(!message.contains("--no-hotkeys"), "{message}");
        }

        let (response, _) = wm.handle_command(Command::Hotkeys);
        let Response::Hotkeys { hotkeys } = response else {
            panic!("{response:?}");
        };
        assert_eq!(hotkeys["gate"], "off");
        assert_eq!(hotkeys["hook"], "dry-run");
        assert_eq!(hotkeys["errors"], serde_json::json!([]));
    }

    #[test]
    fn a_hook_that_failed_to_start_says_so_and_keeps_saying_so() {
        let dir = std::env::temp_dir().join(format!("mochi-hookless-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let keys = dir.join("hotkeys");
        std::fs::write(&keys, "alt + h : focus left\n").expect("write");

        let (mut wm, _) = manager(vec![window(1, "Editor")]);
        let _ = wm.load_hotkey_file(keys, Vec::new());
        wm.take_hook(Err(anyhow::anyhow!("hook refused: access is denied (5)")));

        for command in [
            Command::SetHotkeys {
                state: mochi_client::BooleanState::Enable,
            },
            Command::ToggleGameMode,
        ] {
            let (response, _) = wm.handle_command(command);
            let message = response.error_message().unwrap_or_default().to_owned();
            assert!(message.contains("could not be installed"), "{message}");
            assert!(!message.contains("--no-hotkeys"), "{message}");
            assert!(!message.contains("dry run"), "{message}");
        }

        for when in ["after the failed start", "after a reload"] {
            let (response, _) = wm.handle_command(Command::Hotkeys);
            let Response::Hotkeys { hotkeys } = response else {
                panic!("{response:?}");
            };
            assert_eq!(hotkeys["gate"], "off", "{when}");
            assert_eq!(hotkeys["hook"], "failed", "{when}");
            assert_eq!(
                hotkeys["bindings"].as_array().map(Vec::len),
                Some(1),
                "{when}"
            );
            let errors = hotkeys["errors"].as_array().cloned().unwrap_or_default();
            assert_eq!(errors.len(), 1, "{when}: {errors:?}");
            let sentence = errors[0].as_str().unwrap_or_default();
            assert!(
                sentence.contains("could not be installed"),
                "{when}: {sentence}"
            );
            assert!(!sentence.contains("access is denied"), "{when}: {sentence}");
            wm.reload_hotkeys();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_window_that_refuses_to_come_back_stays_in_the_record() {
        let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Browser")]);
        // Off screen, by Mochi, recorded.
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        assert!(wm.hidden.lock().unwrap().contains(Hwnd(1)));

        // Now it cannot be uncloaked: an elevated window, a dead shell proxy,
        // a window with no application view.
        platform.cannot_be_restored(Hwnd(1));
        wm.handle_command(Command::FocusWorkspace { index: 0 });

        // The record was cleared before the call, so the window used to end up
        // still cloaked and in no list at all: out of the restore hook, out of
        // the crash mirror, out of reach of `restore-windows`. Unrecoverable
        // without another window manager.
        assert!(
            wm.hidden.lock().unwrap().contains(Hwnd(1)),
            "a window that refused to come back was forgotten while still hidden"
        );
    }

    #[test]
    fn a_window_opened_while_paused_is_managed_when_tiling_comes_back() {
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);
        wm.handle_command(Command::TogglePause);
        assert!(wm.state().is_paused);

        // The desktop carries on while Mochi is not arranging it.
        platform
            .windows
            .lock()
            .unwrap()
            .push(window(2, "Opened while paused"));
        wm.on_window_event(WindowEventKind::Created, Hwnd(2));
        assert!(
            wm.state().window(WindowId(2)).is_none(),
            "a paused daemon should not be tiling anything yet"
        );

        wm.handle_command(Command::TogglePause);

        // Pause used to be one-way: windows still left the model while it was
        // on, but nothing that appeared could get back in, so this window
        // stayed untiled over the layout for the rest of the session.
        assert!(
            wm.state().window(WindowId(2)).is_some(),
            "the window opened during the pause was never picked up"
        );
    }

    #[test]
    fn a_shell_class_with_a_version_suffix_is_still_the_shell() {
        use crate::platform::types::{Unmanageable, is_manageable};
        for class in [
            "XamlExplorerHostIslandWindow_WASDK",
            "TopLevelWindowForOverflowXamlIsland",
            "Windows.UI.Composition.DesktopWindowContentBridge_1234",
        ] {
            let mut w = window(1, "Shell surface");
            w.class = class.into();
            assert_eq!(
                is_manageable(&w),
                Err(Unmanageable::ShellClass),
                "{class} was managed like an ordinary window"
            );
        }
    }

    #[test]
    fn a_window_mochi_never_managed_does_not_keep_the_foreground_when_it_dies() {
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);

        // A window Mochi does not manage can still take the foreground, and
        // the cache is written for every window, managed or not.
        let mut stray = window(9, "A dialog");
        stray.ex_style = crate::platform::types::ex_style::WS_EX_TOOLWINDOW;
        platform.windows.lock().unwrap().push(stray);
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(9));
        assert_eq!(wm.foreground, Some(Hwnd(9)));

        wm.on_window_event(WindowEventKind::Destroyed, Hwnd(9));

        // It died unmanaged, so the lookup in `unmanage` returned early. The
        // handle used to stay cached for good, and Windows reuses handle
        // values: the next window to inherit 9 could never be focused, because
        // `focus_hwnd` refuses a handle it believes already has the foreground.
        assert_eq!(
            wm.foreground, None,
            "a dead unmanaged window kept the foreground"
        );
    }

    #[test]
    fn a_hotkey_file_that_changed_its_name_is_still_the_hotkey_file() {
        let (mut wm, _) = manager(vec![window(1, "Editor")]);
        let dir = std::env::temp_dir().join(format!("mochi-route-{}", std::process::id()));
        let preferred = dir.join("hotkeys");
        let legacy = dir.join("whkdrc");

        // What startup found, and what the watcher reports for the rest of the
        // session: it captures one path and never changes it.
        wm.hotkey_path = Some(legacy.clone());
        wm.hotkey_candidates = vec![preferred.clone(), legacy.clone()];
        assert!(wm.is_the_hotkey_file(&legacy));

        // The user renames the file, so a reload moves the path it reads.
        wm.hotkey_path = Some(preferred.clone());

        // The watcher still reports the old name. Comparing that against the
        // path in hand answered "this is mochi.json", so every later save of
        // the hotkey file ran a full configuration reload: the bindings were
        // never re-read, and the reload threw away the rules and the layouts a
        // command had set.
        assert!(
            wm.is_the_hotkey_file(&legacy),
            "a hotkey save after the rename was mistaken for a config change"
        );
        assert!(wm.is_the_hotkey_file(&preferred));
        let elsewhere = std::env::temp_dir().join("mochi.json");
        assert!(!wm.is_the_hotkey_file(&elsewhere));
    }

    #[test]
    fn a_hotkey_path_given_on_the_command_line_is_the_only_one_that_counts() {
        let (mut wm, _) = manager(vec![window(1, "Editor")]);
        let named = std::env::temp_dir().join("named-keys");
        wm.hotkey_path = Some(named.clone());
        // No candidates is what `--hotkeys` produces: that file and no other.
        wm.hotkey_candidates = Vec::new();
        assert!(wm.is_the_hotkey_file(&named));
        assert!(!wm.is_the_hotkey_file(&std::env::temp_dir().join("whkdrc")));
    }

    #[test]
    fn crossing_to_an_empty_screen_takes_the_keyboard_with_it() {
        // The two-monitor case that bites in practice: windows on one screen,
        // nothing on the other. The model moves its focused monitor and names
        // no window to focus, because there is none. Left there, the keyboard
        // stays on the screen the user just navigated away from while every
        // border says nothing is focused, so the next thing typed goes into a
        // window they are no longer looking at.
        let (mut wm, platform) = manager_on(
            vec![window(1, "Editor"), window(2, "Browser")],
            vec![main_screen(), portrait_screen()],
        );
        platform.focused.lock().unwrap().clear();
        assert_eq!(platform.desktop_focus.load(Ordering::SeqCst), 0);

        wm.handle_command(Command::FocusMonitor { index: 1 });

        assert_eq!(wm.state().focused_monitor_idx(), 1, "the model did cross");
        assert!(
            wm.state().focused_window_id().is_none(),
            "there is nothing on the empty screen to focus"
        );
        assert_eq!(
            platform.desktop_focus.load(Ordering::SeqCst),
            1,
            "the keyboard was left behind on the screen with the windows"
        );
        assert!(
            platform.focused.lock().unwrap().is_empty(),
            "a window was focused on a screen that has none: {:?}",
            platform.focused.lock().unwrap()
        );
    }

    #[test]
    fn sending_the_only_window_to_another_screen_leaves_the_keyboard_behind() {
        let (mut wm, platform) = manager_on_focused_on(
            vec![window(1, "Editor")],
            vec![main_screen(), portrait_screen()],
            Hwnd(1),
        );
        platform.focused.lock().unwrap().clear();
        assert_eq!(wm.foreground, Some(Hwnd(1)), "it starts on the window");

        assert_eq!(
            wm.handle_command(Command::SendToMonitor { index: 1 }).0,
            Response::Ok
        );

        assert_eq!(wm.state().locate_window(WindowId(1)), Some((1, 0)));
        assert_eq!(wm.state().focused_monitor_idx(), 0, "send stays");
        assert_eq!(
            platform.desktop_focus.load(Ordering::SeqCst),
            1,
            "the keyboard went along with the window that was sent away"
        );
        assert_eq!(wm.foreground, None);
    }

    #[test]
    fn sending_a_window_another_one_holds_the_keyboard_from_takes_nothing() {
        let (mut wm, platform) = manager_on_focused_on(
            vec![window(1, "Editor"), window(2, "Browser")],
            vec![main_screen(), portrait_screen()],
            Hwnd(2),
        );
        wm.handle_command(Command::SendToMonitor { index: 1 });
        assert_eq!(wm.foreground, Some(Hwnd(1)), "the one left gets the keys");
        assert_eq!(platform.desktop_focus.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn switching_to_an_empty_workspace_does_not_leave_the_keyboard_on_a_cloaked_window() {
        // The common half of the same defect, on one screen: every window of
        // the workspace goes off screen, including the one holding the
        // keyboard, and the model names nothing to focus because the workspace
        // arrived at is empty. Left there, the daemon believes the foreground
        // is a window it has just cloaked, and Windows hands the keyboard to
        // whatever it likes, which can be a window on another monitor.
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Editor"), window(2, "Browser")], Hwnd(2));
        platform.focused.lock().unwrap().clear();
        assert_eq!(wm.foreground, Some(Hwnd(2)), "it starts on a real window");

        wm.handle_command(Command::FocusWorkspace { index: 1 });

        assert_eq!(
            platform.desktop_focus.load(Ordering::SeqCst),
            1,
            "the keyboard was left on a window that is now off screen"
        );
        assert_eq!(
            wm.foreground, None,
            "the daemon still believes a cloaked window holds the keyboard"
        );
    }

    #[test]
    fn the_doctor_reports_a_tile_held_by_a_window_that_is_not_there() {
        // The check the 961 tests cannot do for themselves. They drive a fake
        // desktop that only changes when Mochi changes it, so the model and
        // the screen can never drift apart in a test the way they do on a real
        // one. `doctor` asks the question against whatever desktop is actually
        // there, which is where every defect of this kind has been found.
        let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Browser")]);
        for info in platform.windows.lock().unwrap().iter_mut() {
            if info.hwnd == Hwnd(2) {
                info.cloaked = true;
            }
        }

        let Response::Doctor { doctor } = wm.handle_command(Command::Doctor).0 else {
            panic!("doctor answered with the wrong kind of response");
        };
        let findings = doctor["findings"].as_array().expect("findings is a list");
        assert_eq!(findings.len(), 1, "{doctor:#}");
        assert_eq!(findings[0]["kind"], "hole");
        assert_eq!(findings[0]["title"], "Browser");
    }

    #[test]
    fn the_doctor_says_when_a_window_is_swallowing_every_hotkey() {
        // The finding that cost the most to work out by hand, and the one
        // nothing else can tell you. A low-level keyboard hook in a normal
        // process is given no key presses at all while a window that outranks
        // it holds the focus. Every binding stops working, but only inside
        // that one window, and neither the screen nor the log says a word. It
        // is indistinguishable from the hotkeys being broken.
        let mut admin = window(9, "Administrator: Terminal");
        // An unreadable executable is exactly what a process Mochi may not
        // open looks like, which is the same boundary that blocks the hook.
        admin.exe = String::new();
        let (mut wm, _platform) = manager(vec![window(1, "Editor"), admin]);

        let Response::Doctor { doctor } = wm.handle_command(Command::Doctor).0 else {
            panic!("doctor answered with the wrong kind of response");
        };
        let findings = doctor["findings"].as_array().expect("a list");
        let blocked: Vec<_> = findings
            .iter()
            .filter(|f| f["kind"] == "hotkeys-blocked")
            .collect();
        assert_eq!(blocked.len(), 1, "{doctor:#}");
        assert_eq!(blocked[0]["title"], "Administrator: Terminal");
    }

    #[test]
    fn the_doctor_says_when_the_file_asks_for_rights_the_daemon_does_not_have() {
        let (mut wm, _platform) = manager(vec![window(1, "Editor")]);
        wm.session.elevated_configured = true;
        wm.session.elevated = false;

        let Response::Doctor { doctor } = wm.diagnose() else {
            panic!("doctor answered with the wrong kind of response");
        };
        assert_eq!(doctor["elevated"], false);
        let findings = doctor["findings"].as_array().expect("a list");
        assert_eq!(findings.len(), 1, "{doctor:#}");
        assert_eq!(findings[0]["kind"], "not-elevated");

        // Started with the rights the file asks for: nothing to report.
        wm.session.elevated = true;
        let Response::Doctor { doctor } = wm.diagnose() else {
            panic!("doctor answered with the wrong kind of response");
        };
        assert_eq!(doctor["elevated"], true);
        assert!(
            doctor["findings"].as_array().expect("a list").is_empty(),
            "{doctor:#}"
        );
    }

    #[test]
    fn the_doctor_reports_a_hidden_window_it_can_no_longer_put_back() {
        let mut stuck = window(5, "Hidden and out of reach");
        stuck.exe = String::new();
        stuck.cloaked = true;
        let (wm, _platform) = manager(vec![window(1, "Editor"), stuck]);
        record(&wm.hidden).hide(Hwnd(5), HidingBehaviour::Cloak);

        let Response::Doctor { doctor } = wm.diagnose() else {
            panic!("doctor answered with the wrong kind of response");
        };
        let findings = doctor["findings"].as_array().expect("a list");
        assert!(
            findings.iter().any(|f| f["kind"] == "cannot-restore"),
            "a window Mochi hid and can no longer reach went unreported: {doctor:#}"
        );
    }

    #[test]
    fn the_doctor_is_quiet_when_the_model_and_the_desktop_agree() {
        // The other half: a check that always finds something is a check
        // nobody reads.
        let (mut wm, _platform) = manager(vec![window(1, "Editor"), window(2, "Browser")]);
        let Response::Doctor { doctor } = wm.handle_command(Command::Doctor).0 else {
            panic!("doctor answered with the wrong kind of response");
        };
        assert!(
            doctor["findings"].as_array().expect("a list").is_empty(),
            "{doctor:#}"
        );
        assert_eq!(doctor["managed"], 2);
    }

    #[test]
    fn a_window_cloaked_behind_mochis_back_does_not_keep_its_tile() {
        // Measured on his desktop: three windows tiled as a half and two
        // quarters, one quarter empty, because a shell-cloaked window still
        // held it. `mochic restore-windows` could not help -- Mochi had no
        // record of hiding it, because it was not Mochi that hid it. Whatever
        // took the window away raised no event Mochi acted on, and the model
        // went on reserving a share of the screen for a window nobody could
        // see, squeezing the other two around a hole.
        let (mut wm, platform) = manager(vec![
            window(1, "Editor"),
            window(2, "Browser"),
            window(3, "Chat"),
        ]);
        assert!(wm.state().is_managed(window_id(Hwnd(3))));

        // Cloaked by something that is not Mochi, with nothing written down.
        for info in platform.windows.lock().unwrap().iter_mut() {
            if info.hwnd == Hwnd(3) {
                info.cloaked = true;
            }
        }
        assert!(!wm.we_hid(Hwnd(3)), "the test cloaked it, not Mochi");

        wm.on_event(Event::Window {
            kind: WindowEventKind::Foreground,
            hwnd: Hwnd(1),
        });

        assert!(
            !wm.state().is_managed(window_id(Hwnd(3))),
            "a window that is off screen still holds a tile"
        );
        assert!(
            wm.state().is_managed(window_id(Hwnd(1))) && wm.state().is_managed(window_id(Hwnd(2))),
            "the windows that are still on screen were swept up too"
        );
    }

    #[test]
    fn a_drag_does_not_pay_for_the_off_screen_sweep() {
        // The sweep asks DWM for every visible window's cloak state, which is
        // a cross-process call. LocationChange arrives hundreds of times a
        // second while a window is being dragged, and nothing it reports can
        // have changed a window's visibility, so the sweep must not run there.
        // Asserted through behaviour rather than a call count: a window that
        // has gone off screen survives a drag event and is only let go of by
        // an event that could actually mean something.
        let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Browser")]);
        for info in platform.windows.lock().unwrap().iter_mut() {
            if info.hwnd == Hwnd(2) {
                info.cloaked = true;
            }
        }

        wm.on_event(Event::Window {
            kind: WindowEventKind::LocationChange,
            hwnd: Hwnd(1),
        });
        assert!(
            wm.state().is_managed(window_id(Hwnd(2))),
            "the drag path paid for the sweep"
        );

        wm.on_event(Event::Window {
            kind: WindowEventKind::Foreground,
            hwnd: Hwnd(1),
        });
        assert!(
            !wm.state().is_managed(window_id(Hwnd(2))),
            "an event that can mean something did not sweep"
        );
    }

    fn marked(info: WindowInfo) -> WindowInfo {
        WindowInfo {
            no_tiling: true,
            ..info
        }
    }

    fn window_event(wm: &mut WindowManager, kind: WindowEventKind, hwnd: isize) {
        wm.on_event(Event::Window {
            kind,
            hwnd: Hwnd(hwnd),
        });
    }

    /// How often one window was moved and how often cloaked or uncloaked.
    fn touches(platform: &FakePlatform, hwnd: isize) -> (usize, usize) {
        let moves = platform
            .history
            .lock()
            .unwrap()
            .iter()
            .filter(|(h, _)| *h == Hwnd(hwnd))
            .count();
        let cloaks = platform
            .cloaks
            .lock()
            .unwrap()
            .iter()
            .filter(|(h, _)| *h == Hwnd(hwnd))
            .count();
        (moves, cloaks)
    }

    #[test]
    fn a_window_marked_no_tiling_is_not_managed_when_it_appears() {
        // One already on the desktop at startup, one that appears later.
        let (mut wm, platform) = manager(vec![
            process_window(1, "Editor", 10),
            marked(process_window(2, "Placed one", 20)),
        ]);
        assert!(wm.state().is_managed(window_id(Hwnd(1))));
        assert!(
            !wm.state().is_managed(window_id(Hwnd(2))),
            "a marked window was adopted at startup"
        );

        platform
            .windows
            .lock()
            .unwrap()
            .push(marked(process_window(3, "Placed two", 20)));
        for kind in [
            WindowEventKind::Created,
            WindowEventKind::Shown,
            WindowEventKind::Uncloaked,
            WindowEventKind::MinimizeEnd,
            WindowEventKind::Foreground,
        ] {
            window_event(&mut wm, kind, 3);
            assert!(
                !wm.state().is_managed(window_id(Hwnd(3))),
                "a marked window was managed on {kind:?}"
            );
        }
        assert_eq!(touches(&platform, 2), (0, 0), "a marked window was touched");
        assert_eq!(touches(&platform, 3), (0, 0), "a marked window was touched");

        // The same process, unmarked, is tiled as before.
        platform
            .windows
            .lock()
            .unwrap()
            .push(process_window(4, "Own terminal", 20));
        window_event(&mut wm, WindowEventKind::Shown, 4);
        assert!(wm.state().is_managed(window_id(Hwnd(4))));
        assert!(platform.rect_of(Hwnd(4)).is_some(), "it was never tiled");
    }

    #[test]
    fn manage_and_why_refuse_a_marked_window() {
        let (mut wm, platform) = manager(vec![window(1, "One"), marked(window(2, "Placed"))]);
        wm.foreground = Some(Hwnd(2));

        let (response, _) = wm.handle_command(Command::Manage);
        assert!(response.error_message().is_some(), "{response:?}");
        assert!(!wm.state().is_managed(window_id(Hwnd(2))));
        assert!(platform.rect_of(Hwnd(2)).is_none());

        let (Response::Why { why }, _) = wm.handle_command(Command::Why) else {
            panic!("why did not answer with an explanation");
        };
        assert_eq!(why["managed"], false);
        assert_eq!(why["reason"], "no-tiling marker");
        assert_eq!(why["overridable"], false);
    }

    #[test]
    fn a_managed_window_that_gets_marked_leaves_on_the_next_event_and_is_not_moved_again() {
        let (mut wm, platform) = manager(vec![
            process_window(1, "Placed", 20),
            process_window(2, "Own terminal", 20),
        ]);
        assert!(wm.state().is_managed(window_id(Hwnd(1))));
        assert!(wm.state().is_managed(window_id(Hwnd(2))));

        // Whoever placed it marks it and moves it to a place of its own. The
        // move is the first thing Mochi hears.
        platform.mark_no_tiling(Hwnd(1), true);
        platform.moves_by_itself(Hwnd(1), Rect::new(100, 100, 900, 700));
        platform.clear_history();
        platform.cloaks.lock().unwrap().clear();
        window_event(&mut wm, WindowEventKind::LocationChange, 1);
        assert!(
            !wm.state().is_managed(window_id(Hwnd(1))),
            "the marked window kept its tile"
        );
        assert!(wm.state().is_managed(window_id(Hwnd(2))));
        assert!(
            platform.rect_of(Hwnd(2)).is_some(),
            "the window left behind did not get the room"
        );

        // Nothing that follows moves or hides it again.
        for kind in [
            WindowEventKind::LocationChange,
            WindowEventKind::MoveSizeEnd,
            WindowEventKind::Foreground,
            WindowEventKind::Shown,
            WindowEventKind::NameChange,
        ] {
            window_event(&mut wm, kind, 1);
        }
        wm.handle_command(Command::Retile);
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        wm.handle_command(Command::FocusWorkspace { index: 0 });
        assert!(!wm.state().is_managed(window_id(Hwnd(1))));
        assert_eq!(
            touches(&platform, 1),
            (0, 0),
            "the marked window was moved or hidden after it left"
        );
        assert!(wm.state().is_managed(window_id(Hwnd(2))));
    }

    #[test]
    fn a_marked_window_mochi_hid_is_uncloaked_as_it_leaves() {
        let (mut wm, platform) = manager(vec![window(1, "Placed"), window(2, "Editor")]);
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        assert!(wm.we_hid(Hwnd(1)), "the workspace switch did not hide it");
        platform.cloaks.lock().unwrap().clear();

        platform.mark_no_tiling(Hwnd(1), true);
        window_event(&mut wm, WindowEventKind::LocationChange, 2);

        assert!(!wm.state().is_managed(window_id(Hwnd(1))));
        assert_eq!(
            *platform.cloaks.lock().unwrap(),
            vec![(Hwnd(1), false)],
            "the marked window was left cloaked"
        );
        assert!(!wm.we_hid(Hwnd(1)), "the record still owes it back");
        assert!(wm.we_hid(Hwnd(2)), "the other hidden window was disturbed");

        platform.clear_history();
        platform.cloaks.lock().unwrap().clear();
        wm.handle_command(Command::FocusWorkspace { index: 0 });
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        assert_eq!(touches(&platform, 1), (0, 0));
    }

    #[test]
    fn a_window_whose_marker_is_removed_is_taken_again_on_its_next_show_or_focus() {
        for kind in [WindowEventKind::Shown, WindowEventKind::Foreground] {
            let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Placed")]);
            platform.mark_no_tiling(Hwnd(2), true);
            window_event(&mut wm, WindowEventKind::LocationChange, 1);
            assert!(!wm.state().is_managed(window_id(Hwnd(2))));

            platform.mark_no_tiling(Hwnd(2), false);
            window_event(&mut wm, kind, 2);
            assert!(
                wm.state().is_managed(window_id(Hwnd(2))),
                "an unmarked window was not taken back on {kind:?}"
            );
        }
    }

    #[test]
    fn a_scratchpad_window_that_gets_marked_is_let_go_and_not_moved_again() {
        for on_screen in [true, false] {
            let (mut wm, platform) = scratch_manager(vec![
                process_window(1, "Editor", 10),
                process_window(2, "scratch", 20),
            ]);
            assert_eq!(toggle(&mut wm), Response::Ok);
            if !on_screen {
                assert_eq!(toggle(&mut wm), Response::Ok);
                assert!(wm.we_hid(Hwnd(2)));
            }
            platform.clear_history();
            platform.cloaks.lock().unwrap().clear();

            platform.mark_no_tiling(Hwnd(2), true);
            window_event(&mut wm, WindowEventKind::LocationChange, 2);
            assert_eq!(
                wm.scratchpad_holding(Hwnd(2)),
                None,
                "the scratchpad kept a marked window"
            );
            assert!(!wm.we_hid(Hwnd(2)), "the marked window was left cloaked");
            let uncloaks: &[bool] = if on_screen { &[] } else { &[false] };
            assert_eq!(cloak_calls(&platform, Hwnd(2)), uncloaks);
            platform.cloaks.lock().unwrap().clear();

            // The next toggle starts the command again rather than reach for it.
            toggle(&mut wm);
            window_event(&mut wm, WindowEventKind::Shown, 2);
            toggle(&mut wm);
            assert_eq!(wm.scratchpad_holding(Hwnd(2)), None);
            assert!(!wm.state().is_managed(window_id(Hwnd(2))));
            assert_eq!(
                touches(&platform, 2),
                (0, 0),
                "the marked window was moved or hidden after it was let go"
            );
        }
    }

    #[test]
    fn a_window_mochi_hid_itself_keeps_its_place() {
        // The other side of the guard. Switching workspace takes every window
        // of the old one off screen on purpose, and those are written down.
        // Sweeping them up here would unmanage the whole workspace the moment
        // the user left it.
        let (mut wm, _platform) = manager(vec![window(1, "Editor"), window(2, "Browser")]);
        wm.handle_command(Command::FocusWorkspace { index: 1 });

        wm.on_event(Event::Window {
            kind: WindowEventKind::Foreground,
            hwnd: Hwnd(1),
        });

        assert!(
            wm.state().is_managed(window_id(Hwnd(1))),
            "a window Mochi took off screen itself was forgotten"
        );
    }

    #[test]
    fn the_keyboard_is_never_taken_off_a_window_mochi_does_not_manage() {
        // The rescue exists for a window Mochi moved out from under the user:
        // one it cloaked, or one left behind on a screen the user navigated
        // away from. A window Mochi does not manage is none of those. It was
        // never moved, it is still on screen, and the user is looking straight
        // at it, so taking the keyboard off it and handing it to the desktop
        // undoes a choice the user made and nothing else.
        //
        // Measured on a real desktop before this guard existed: with the
        // foreground on a game an ignore rule had skipped, an unrelated window
        // appearing on the other monitor sent the foreground to "Program
        // Manager", where it stayed. The game could not be typed into at all.
        let (mut wm, platform) = manager_on(
            vec![window(1, "Editor"), window(2, "Browser")],
            vec![main_screen(), portrait_screen()],
        );
        // A window of the user's that Mochi never took: an ignore rule skipped
        // it, or Windows refuses to let Mochi touch it.
        wm.foreground = Some(Hwnd(404));
        assert!(!wm.state().is_managed(window_id(Hwnd(404))));
        platform.desktop_focus.store(0, Ordering::SeqCst);

        wm.handle_command(Command::FocusMonitor { index: 1 });

        assert_eq!(
            platform.desktop_focus.load(Ordering::SeqCst),
            0,
            "the keyboard was taken off a window Mochi does not manage"
        );
        assert_eq!(
            wm.foreground,
            Some(Hwnd(404)),
            "the user's own window lost the keyboard"
        );
    }

    #[test]
    fn switching_to_a_workspace_that_has_windows_leaves_the_desktop_alone() {
        // The guard on the other side: an ordinary workspace switch names a
        // window, so the desktop must never be touched.
        let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Browser")]);
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        platform.desktop_focus.store(0, Ordering::SeqCst);

        wm.handle_command(Command::FocusWorkspace { index: 0 });

        assert_eq!(
            platform.desktop_focus.load(Ordering::SeqCst),
            0,
            "the desktop was focused although the workspace has windows"
        );
        assert!(wm.foreground.is_some(), "it dropped the keyboard entirely");
    }

    #[test]
    fn crossing_to_a_screen_that_has_a_window_focuses_the_window_not_the_desktop() {
        // The other half of the same branch: when there IS something to focus,
        // the desktop must not be touched, or every monitor change would drop
        // the keyboard on the way past.
        //
        // The test has to start on the main screen: a window that is already
        // the foreground is deliberately not focused again, so crossing TO the
        // window under test would prove nothing.
        let mut over_there = window(7, "On the portrait screen");
        over_there.monitor = Some(MonitorId(2));
        let (mut wm, platform) = manager_on_focused_on(
            vec![over_there, window(1, "Editor"), window(2, "Browser")],
            vec![main_screen(), portrait_screen()],
            Hwnd(1),
        );
        platform.focused.lock().unwrap().clear();

        wm.handle_command(Command::FocusMonitor { index: 1 });

        assert_eq!(wm.state().focused_monitor_idx(), 1);
        assert_eq!(
            platform.desktop_focus.load(Ordering::SeqCst),
            0,
            "the desktop was focused although there was a window to focus"
        );
        assert_eq!(
            platform.focused.lock().unwrap().as_slice(),
            &[Hwnd(7)],
            "the window on the other screen was not focused"
        );
    }

    #[test]
    fn unplugging_a_screen_keeps_the_stacks_and_the_floating_windows() {
        let (mut wm, platform) = manager_on(
            vec![window(1, "Editor")],
            vec![main_screen(), portrait_screen()],
        );
        wm.handle_command(Command::FocusMonitor { index: 1 });

        // Two windows stacked together, and one floated by hand, on the screen
        // that is about to go away.
        for hwnd in [7, 8, 9] {
            let mut w = window(hwnd, "On the portrait screen");
            w.monitor = Some(MonitorId(2));
            wm.manage(&w);
        }
        wm.handle_command(Command::FocusStackWindow { index: 0 });
        wm.handle_command(Command::StackAll);
        assert_eq!(wm.state().workspace(1, 0).unwrap().containers().len(), 1);
        wm.handle_command(Command::ToggleFloat);
        assert_eq!(
            wm.state().workspace(1, 0).unwrap().floating_windows().len(),
            1
        );

        platform.set_monitors(vec![main_screen()]);
        wm.refresh_monitors();

        // Rehoming used to flatten the vanished screen window by window and
        // re-ask the rules about each one, so a stack of three came back as
        // three containers and a hand-floated window came back tiled, because
        // no rule ever said to float it.
        let survivor = wm.state().workspace(0, 0).unwrap();
        assert_eq!(
            survivor.floating_windows().len(),
            1,
            "the floating window came back tiled"
        );
        let biggest = survivor
            .containers()
            .iter()
            .map(mochi_core::model::Container::len)
            .max()
            .unwrap_or(0);
        assert_eq!(
            biggest, 2,
            "the stack was flattened into separate containers"
        );
    }

    #[test]
    fn a_window_rehomed_off_a_lost_screen_goes_off_the_air_with_its_workspace() {
        let (mut wm, platform) = manager_on(
            vec![window(1, "Editor")],
            vec![main_screen(), portrait_screen()],
        );
        // A window on the portrait screen, on a workspace index the surviving
        // screen is not looking at.
        wm.handle_command(Command::FocusMonitor { index: 1 });
        wm.handle_command(Command::FocusWorkspace { index: 2 });
        let mut stray = window(7, "On the portrait screen");
        // The helper hardcodes the main screen's id; this one really is over
        // on the portrait panel.
        stray.monitor = Some(MonitorId(2));
        wm.manage(&stray);
        assert!(wm.state().window(WindowId(7)).is_some());
        wm.handle_command(Command::FocusMonitor { index: 0 });
        wm.handle_command(Command::FocusWorkspace { index: 0 });

        let before = platform.cloaks.lock().unwrap().len();
        platform.set_monitors(vec![main_screen()]);
        wm.refresh_monitors();

        // It lands on a workspace nobody is looking at, so it has to go off
        // screen. The retile that follows a display change only ever shows, so
        // dropping the change set left it on screen over the layout while the
        // model called it hidden.
        let after: Vec<_> = platform.cloaks.lock().unwrap()[before..].to_vec();
        assert!(
            after.contains(&(Hwnd(7), true)),
            "the rehomed window was left on screen: {after:?}"
        );
    }

    #[test]
    fn a_window_rehomed_off_a_screen_lost_while_paused_goes_off_screen_on_unpause() {
        let (mut wm, platform) = manager_on(
            vec![window(1, "Editor")],
            vec![main_screen(), portrait_screen()],
        );
        wm.handle_command(Command::FocusMonitor { index: 1 });
        wm.handle_command(Command::FocusWorkspace { index: 2 });
        let mut stray = window(7, "On the portrait screen");
        stray.monitor = Some(MonitorId(2));
        wm.manage(&stray);
        assert!(wm.state().window(WindowId(7)).is_some());
        wm.handle_command(Command::FocusMonitor { index: 0 });
        wm.handle_command(Command::FocusWorkspace { index: 0 });

        wm.handle_command(Command::TogglePause);
        platform.set_monitors(vec![main_screen()]);
        wm.refresh_monitors();
        let before = platform.cloaks.lock().unwrap().len();
        wm.handle_command(Command::TogglePause);

        let after: Vec<_> = platform.cloaks.lock().unwrap()[before..].to_vec();
        assert!(
            after.contains(&(Hwnd(7), true)),
            "the rehomed window stayed on screen after the pause: {after:?}"
        );
        assert!(
            record(&wm.hidden).contains(Hwnd(7)),
            "the hidden record does not name the rehomed window"
        );
    }

    #[test]
    fn a_pause_and_unpause_with_no_display_change_cloaks_nothing() {
        let (mut wm, platform) = manager_on(
            vec![window(1, "Editor"), window(2, "Terminal")],
            vec![main_screen(), portrait_screen()],
        );
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        wm.handle_command(Command::FocusMonitor { index: 1 });
        wm.handle_command(Command::FocusWorkspace { index: 2 });
        let mut other = window(7, "On the portrait screen");
        other.monitor = Some(MonitorId(2));
        wm.manage(&other);
        wm.handle_command(Command::FocusWorkspace { index: 0 });

        let before = platform.cloaks.lock().unwrap().len();
        wm.handle_command(Command::TogglePause);
        wm.handle_command(Command::TogglePause);

        let after: Vec<_> = platform.cloaks.lock().unwrap()[before..].to_vec();
        assert!(
            !after.iter().any(|(_, cloaked)| *cloaked),
            "a pause with nothing changed cloaked windows: {after:?}"
        );
    }

    #[test]
    fn the_keyboard_leaves_a_window_hidden_as_the_pause_ends() {
        let (mut wm, platform) = manager_on(
            vec![window(1, "Editor")],
            vec![main_screen(), portrait_screen()],
        );
        wm.handle_command(Command::FocusMonitor { index: 1 });
        wm.handle_command(Command::FocusWorkspace { index: 2 });
        let mut stray = window(7, "On the portrait screen");
        stray.monitor = Some(MonitorId(2));
        wm.manage(&stray);
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(7));
        assert_eq!(wm.foreground, Some(Hwnd(7)));

        wm.handle_command(Command::TogglePause);
        platform.set_monitors(vec![main_screen()]);
        wm.refresh_monitors();
        let before = platform.desktop_focus.load(Ordering::SeqCst);
        wm.handle_command(Command::TogglePause);

        assert!(record(&wm.hidden).contains(Hwnd(7)));
        assert_ne!(
            wm.foreground,
            Some(Hwnd(7)),
            "the keyboard stayed on a window taken off screen"
        );
        assert!(platform.desktop_focus.load(Ordering::SeqCst) > before);
    }

    #[test]
    fn a_screen_plugged_in_after_startup_gets_the_workspaces_its_entry_describes() {
        // One screen at startup, exactly as his desk was: the daemon comes up
        // with the 4K and the portrait panel still unplugged.
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);
        let json = r#"{
            "monitors": [
                { "workspaces": [ {"name":"1"}, {"name":"2"}, {"name":"3"} ] },
                { "workspaces": [ {"name":"a","layout":"Columns"}, {"name":"b"} ] }
            ]
        }"#;
        wm.visual_config = serde_json::from_str(json).unwrap();
        wm.refresh_monitors();
        assert_eq!(wm.state().monitors().len(), 1);

        // The second panel arrives.
        platform.set_monitors(vec![main_screen(), portrait_screen()]);
        wm.refresh_monitors();
        assert_eq!(wm.state().monitors().len(), 2);

        let fresh = wm.state().monitors().get(1).unwrap();
        assert_eq!(
            fresh.workspaces().len(),
            2,
            "a screen attached after startup came up with its own defaults \
             instead of the entry that describes it"
        );
        assert_eq!(
            fresh.workspaces().get(0).unwrap().name.as_deref(),
            Some("a")
        );
        assert_eq!(
            fresh.workspaces().get(0).unwrap().layout,
            mochi_core::layout::Layout::Columns
        );
    }

    #[test]
    fn plugging_a_screen_in_leaves_the_other_screens_workspaces_alone() {
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);
        let json = r#"{ "monitors": [ { "workspaces": [ {"name":"1","layout":"BSP"} ] },
                                      { "workspaces": [ {"name":"a"} ] } ] }"#;
        wm.visual_config = serde_json::from_str(json).unwrap();
        wm.refresh_monitors();

        // Something a command changed on the screen that is staying put.
        wm.handle_command(Command::ChangeLayout {
            layout: mochi_client::Layout::Columns,
        });
        assert_eq!(
            wm.state().workspace(0, 0).unwrap().layout,
            mochi_core::layout::Layout::Columns
        );

        platform.set_monitors(vec![main_screen(), portrait_screen()]);
        wm.refresh_monitors();

        // Configuring every monitor on a display change would have put this
        // back to BSP, which is the file's answer, not the one in force.
        assert_eq!(
            wm.state().workspace(0, 0).unwrap().layout,
            mochi_core::layout::Layout::Columns,
            "a display change reset a layout that a command had set"
        );
    }

    #[test]
    fn the_container_behaviour_can_be_switched_without_touching_the_file() {
        let (mut wm, _) = manager(vec![window(1, "Editor")]);
        assert_eq!(
            wm.state().window_container_behaviour,
            mochi_core::model::WindowContainerBehaviour::Create
        );

        let (response, _) = wm.handle_command(Command::ToggleWindowContainerBehaviour);
        assert_eq!(response, Response::Ok);
        assert_eq!(
            wm.state().window_container_behaviour,
            mochi_core::model::WindowContainerBehaviour::Append
        );

        // And it takes effect on the next window, not on the next reload.
        wm.manage(&window(2, "Browser"));
        assert_eq!(
            wm.state().workspace(0, 0).unwrap().containers().len(),
            1,
            "the new window should have joined the focused container"
        );

        wm.handle_command(Command::WindowContainerBehaviour {
            behaviour: mochi_client::ContainerBehaviour::Create,
        });
        wm.manage(&window(3, "Terminal"));
        assert_eq!(wm.state().workspace(0, 0).unwrap().containers().len(), 2);
    }

    #[test]
    fn a_maximize_the_user_made_is_followed_into_the_model() {
        // Nothing read `WindowInfo::maximized` anywhere in the daemon, so
        // pressing the maximize button left Windows with the window zoomed and
        // the model still calling it normally tiled. A zoomed window ignores
        // every rectangle `SetWindowPos` gives it, so it sat at full screen
        // refusing its tile, with nothing logged and no command able to explain
        // it. Caught on the real desktop by comparing `rect` with `actual_rect`
        // in `mochic state`.
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Editor"), window(2, "Browser")], Hwnd(2));
        assert!(
            !wm.state().workspace(0, 0).unwrap().is_maximized(),
            "nothing is maximized to begin with"
        );

        platform.user_maximizes(Hwnd(2));
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(2));

        let workspace = wm.state().workspace(0, 0).unwrap();
        assert!(workspace.is_maximized(), "the model did not follow");
        assert_eq!(
            workspace.maximized_window().map(|w| w.id),
            Some(WindowId(2)),
            "it followed the wrong window"
        );

        // And back again when the user restores it.
        platform.user_restores(Hwnd(2));
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(2));
        assert!(
            !wm.state().workspace(0, 0).unwrap().is_maximized(),
            "the model stayed maximized after the user restored it"
        );
    }

    #[test]
    fn mochis_own_maximize_is_not_mistaken_for_the_users() {
        // The ledger's whole job. Mochi maximizing a window produces exactly
        // the same location change the user's button does; without telling them
        // apart, Mochi would read its own work as a user action and toggle
        // straight back off again.
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Editor"), window(2, "Browser")], Hwnd(2));

        wm.handle_command(Command::ToggleMaximize);
        assert!(wm.state().workspace(0, 0).unwrap().is_maximized());

        // Windows now reports it zoomed, and the event arrives.
        platform.user_maximizes(Hwnd(2));
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(2));

        assert!(
            wm.state().workspace(0, 0).unwrap().is_maximized(),
            "Mochi followed its own maximize and toggled it back off"
        );
    }

    #[test]
    fn a_window_that_starts_refusing_loses_its_tile() {
        // What an elevated window looks like to a Mochi that is not elevated:
        // it can be read and enumerated, so it is managed like anything else,
        // and only the first attempt to move it discovers that Windows will
        // not allow it. Keeping it in the layout hands it a tile it can never
        // be put in, so the tile stays empty, its border is drawn around
        // nothing and the other window is squeezed into half a screen for it.
        let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Terminal")]);
        let shared = wm.state().workspace(0, 0).unwrap();
        assert_eq!(shared.containers().len(), 2);
        let shared_width = shared.latest_layout()[0].width();

        platform.refuse(Hwnd(2));
        wm.retile();

        // The next thing that happens is when the model catches up.
        wm.on_event(Event::Window {
            kind: WindowEventKind::Foreground,
            hwnd: Hwnd(1),
        });

        let workspace = wm.state().workspace(0, 0).unwrap();
        assert_eq!(
            workspace.containers().len(),
            1,
            "the window Windows refuses to move still had a tile"
        );
        assert!(
            workspace.latest_layout()[0].width() > shared_width,
            "the window that is left should have the space back, not keep sharing \
             the screen with a tile nothing can be put in"
        );
    }

    #[test]
    fn refusing_commands_for_an_unmanaged_window_actually_refuses_them() {
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);
        wm.handle_command(Command::UnmanagedWindowOperationBehaviour {
            behaviour: mochi_client::OperationBehaviour::NoOp,
        });

        // A window Mochi does not manage has the foreground.
        let mut stray = window(9, "A dialog");
        stray.ex_style = crate::platform::types::ex_style::WS_EX_TOOLWINDOW;
        platform.windows.lock().unwrap().push(stray);
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(9));
        assert!(!wm.foreground_is_managed());

        // The setting was stored, reported by `mochic state` and read by
        // nothing, so `no-op` behaved exactly like `op`.
        let (response, _) = wm.handle_command(Command::Move {
            direction: mochi_client::Direction::Left,
        });
        assert!(
            response.error_message().is_some(),
            "a command aimed at an unmanaged window ran under no-op"
        );

        // A command that names its own target is not aimed at a window and is
        // never refused.
        let (response, _) = wm.handle_command(Command::FocusWorkspace { index: 1 });
        assert_eq!(response, Response::Ok);

        // And under the default the same command runs.
        wm.handle_command(Command::UnmanagedWindowOperationBehaviour {
            behaviour: mochi_client::OperationBehaviour::Op,
        });
        let (response, _) = wm.handle_command(Command::Move {
            direction: mochi_client::Direction::Left,
        });
        assert_eq!(response, Response::Ok);
    }

    #[test]
    fn every_command_aimed_at_the_focus_is_refused_for_an_unmanaged_window() {
        use mochi_client::{Axis, CycleDirection, Direction, Sizing};
        let (mut wm, platform) = manager(vec![window(1, "Draft"), window(2, "Notes")]);
        wm.handle_command(Command::UnmanagedWindowOperationBehaviour {
            behaviour: mochi_client::OperationBehaviour::NoOp,
        });

        // A dialog Mochi does not manage is in front of the managed windows.
        let mut stray = window(9, "Save changes?");
        stray.ex_style = crate::platform::types::ex_style::WS_EX_TOOLWINDOW;
        platform.windows.lock().unwrap().push(stray);
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(9));
        assert!(!wm.foreground_is_managed());

        platform.clear_history();
        platform.shows.lock().unwrap().clear();
        let named = |name: &str| name.to_owned();
        for command in [
            Command::Close,
            Command::Minimize,
            Command::Focus {
                direction: Direction::Left,
            },
            Command::CycleFocus {
                direction: CycleDirection::Next,
            },
            Command::Move {
                direction: Direction::Left,
            },
            Command::CycleMove {
                direction: CycleDirection::Next,
            },
            Command::ResizeAxis {
                axis: Axis::Horizontal,
                sizing: Sizing::Increase,
            },
            Command::ResizeEdge {
                direction: Direction::Right,
                sizing: Sizing::Increase,
            },
            Command::Promote,
            Command::PromoteFocus,
            Command::ToggleFloat,
            Command::ToggleMaximize,
            Command::ToggleMonocle,
            Command::Unmanage,
            Command::Stack {
                direction: Direction::Left,
            },
            Command::Unstack,
            Command::StackAll,
            Command::UnstackAll,
            Command::CycleStack {
                direction: CycleDirection::Next,
            },
            Command::FocusStackWindow { index: 0 },
            Command::MoveToWorkspace { index: 1 },
            Command::SendToWorkspace { index: 1 },
            Command::MoveToNamedWorkspace { name: named("2") },
            Command::SendToNamedWorkspace { name: named("2") },
            Command::MoveToMonitor { index: 0 },
            Command::SendToMonitor { index: 0 },
        ] {
            let name = command.name();
            let (response, _) = wm.handle_command(command);
            assert_eq!(
                response.error_message(),
                Some("the focused window is not managed"),
                "{name} ran under no-op while a window Mochi does not manage was in front"
            );
        }
        assert!(
            platform.closes.lock().unwrap().is_empty(),
            "a window the user did not point at was asked to close"
        );
        assert!(
            platform.shows.lock().unwrap().is_empty(),
            "a window was minimized, maximized or hidden although every command was refused"
        );
        assert!(
            platform.history.lock().unwrap().is_empty(),
            "a window was moved"
        );
        assert_eq!(wm.state().all_window_ids().count(), 2);
    }

    #[test]
    fn the_three_other_behaviours_reach_the_model() {
        let (mut wm, _) = manager(vec![window(1, "Editor")]);

        wm.handle_command(Command::CrossMonitorMoveBehaviour {
            behaviour: mochi_client::MoveBehaviour::Insert,
        });
        wm.handle_command(Command::WindowHidingBehaviour {
            behaviour: mochi_client::HidingBehaviour::Minimize,
        });
        wm.handle_command(Command::UnmanagedWindowOperationBehaviour {
            behaviour: mochi_client::OperationBehaviour::NoOp,
        });

        assert_eq!(
            wm.state().cross_monitor_move_behaviour,
            mochi_core::model::MoveBehaviour::Insert
        );
        assert_eq!(
            wm.state().window_hiding_behaviour,
            mochi_core::model::HidingBehaviour::Minimize
        );
        assert_eq!(
            wm.state().unmanaged_window_operation_behaviour,
            mochi_core::model::OperationBehaviour::NoOp
        );
    }

    #[test]
    fn a_manage_rule_added_at_runtime_adopts_the_window_it_describes() {
        // A tool window: skipped by the heuristics, and skipped for a reason a
        // manage rule is allowed to overrule.
        let mut tool = window(3, "The palette");
        tool.exe = "Palette.exe".into();
        tool.ex_style = crate::platform::types::ex_style::WS_EX_TOOLWINDOW;

        let (mut wm, _) = manager(vec![window(1, "Editor"), tool]);
        assert_eq!(wm.state().all_window_ids().count(), 1, "skipped at startup");

        let (response, _) = wm.handle_command(Command::ManageRule {
            identifier: mochi_client::RuleIdentifier::Exe,
            id: "Palette.exe".into(),
            matching_strategy: mochi_client::MatchingStrategy::Equals,
        });
        assert_eq!(response, Response::Ok);

        // The window that was already on the desktop, not merely the next one
        // the application opens.
        assert_eq!(wm.state().all_window_ids().count(), 2);
        assert!(wm.state().window(WindowId(3)).is_some());
    }

    #[test]
    fn a_manage_rule_is_not_quietly_filed_as_a_float_rule() {
        let (mut wm, _) = manager(vec![window(1, "Editor")]);
        wm.handle_command(Command::ManageRule {
            identifier: mochi_client::RuleIdentifier::Exe,
            id: "Palette.exe".into(),
            matching_strategy: mochi_client::MatchingStrategy::Equals,
        });
        assert_eq!(wm.state().rules.manage_rules.len(), 1);
        assert!(
            wm.state().rules.floating_applications.is_empty(),
            "a manage rule that lands in the floating list would float every \
             window it was meant to rescue"
        );
    }

    #[test]
    fn the_same_rule_sent_again_is_kept_once() {
        let (mut wm, _) = manager(vec![window(1, "Editor")]);
        let rules = |wm: &WindowManager| {
            let r = &wm.state().rules;
            [
                r.ignore_rules.len(),
                r.own_ignore_rules.len(),
                r.floating_applications.len(),
                r.manage_rules.len(),
            ]
        };
        let before = rules(&wm);
        for _ in 0..3 {
            for command in [
                Command::IgnoreRule {
                    identifier: mochi_client::RuleIdentifier::Exe,
                    id: "Wallpaper.exe".into(),
                    matching_strategy: mochi_client::MatchingStrategy::Equals,
                },
                Command::FloatRule {
                    identifier: mochi_client::RuleIdentifier::Class,
                    id: "Palette".into(),
                    matching_strategy: mochi_client::MatchingStrategy::Equals,
                },
                Command::ManageRule {
                    identifier: mochi_client::RuleIdentifier::Title,
                    id: "Notes".into(),
                    matching_strategy: mochi_client::MatchingStrategy::Contains,
                },
            ] {
                let (response, _) = wm.handle_command(command);
                assert_eq!(response, Response::Ok);
            }
        }
        let grown: Vec<usize> = rules(&wm)
            .iter()
            .zip(before)
            .map(|(after, before)| after - before)
            .collect();
        assert_eq!(grown, [1, 1, 1, 1]);
        assert_eq!(wm.added_rules.len(), 3);
    }

    #[test]
    fn an_ignore_rule_typed_at_the_keyboard_outranks_a_later_manage_rule() {
        let (mut wm, _) = manager(vec![window(1, "One"), window(2, "Two")]);
        wm.handle_command(Command::IgnoreRule {
            identifier: mochi_client::RuleIdentifier::Exe,
            id: "Editor.exe".into(),
            matching_strategy: mochi_client::MatchingStrategy::Equals,
        });
        wm.handle_command(Command::ManageRule {
            identifier: mochi_client::RuleIdentifier::Exe,
            id: "Editor.exe".into(),
            matching_strategy: mochi_client::MatchingStrategy::Equals,
        });
        // The user's own word is the last one, whichever order the two arrive
        // in. Otherwise a rule file could cancel what they typed themselves.
        assert_eq!(wm.state().all_window_ids().count(), 0);
    }

    #[test]
    fn a_workspace_rule_pointed_at_a_screen_that_is_not_there_is_refused() {
        let (mut wm, _) = manager(vec![window(1, "Editor")]);
        let (response, _) = wm.handle_command(Command::WorkspaceRule {
            identifier: mochi_client::RuleIdentifier::Exe,
            id: "Editor.exe".into(),
            monitor: 4,
            workspace: 0,
            initial_only: false,
            matching_strategy: mochi_client::MatchingStrategy::Equals,
        });
        assert!(
            response.error_message().is_some(),
            "a rule that routes nowhere would only show up as a window that \
             never opens where it was told to"
        );
        assert!(wm.workspace_rules.is_empty());
    }

    #[test]
    fn a_rule_added_for_a_screen_follows_it_when_the_screens_are_renumbered() {
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);
        platform.set_monitors(vec![main_screen(), portrait_screen()]);
        wm.refresh_monitors();
        let (response, _) = wm.handle_command(Command::WorkspaceRule {
            identifier: mochi_client::RuleIdentifier::Exe,
            id: "Mail.exe".into(),
            monitor: 1,
            workspace: 0,
            initial_only: false,
            matching_strategy: mochi_client::MatchingStrategy::Equals,
        });
        assert_eq!(response, Response::Ok);

        // Windows hands the same two screens out the other way round.
        platform.set_monitors(vec![portrait_screen(), main_screen()]);
        wm.refresh_monitors();
        let portrait = wm
            .state()
            .monitors()
            .iter()
            .position(|m| m.device == portrait_screen().device_name)
            .expect("the portrait screen is attached");
        assert_eq!(portrait, 0);
        let routed: Vec<usize> = wm.workspace_rules.iter().map(|r| r.monitor).collect();
        assert_eq!(
            routed,
            [portrait],
            "the rule went to whichever screen took index 1"
        );

        // Unplugged: the rule waits instead of landing on the other screen.
        platform.set_monitors(vec![main_screen()]);
        wm.refresh_monitors();
        assert!(wm.workspace_rules.is_empty());
    }

    #[test]
    fn a_workspace_rule_added_at_runtime_routes_the_next_window() {
        let (mut wm, _) = manager(vec![window(1, "Editor")]);
        let (response, _) = wm.handle_command(Command::WorkspaceRule {
            identifier: mochi_client::RuleIdentifier::Exe,
            id: "Mail.exe".into(),
            monitor: 0,
            workspace: 3,
            initial_only: false,
            matching_strategy: mochi_client::MatchingStrategy::Equals,
        });
        assert_eq!(response, Response::Ok);

        let mut mail = window(7, "Inbox");
        mail.exe = "Mail.exe".into();
        wm.manage(&mail);

        assert_eq!(wm.state().workspace(0, 3).unwrap().containers().len(), 1);
    }

    #[test]
    fn a_workspace_rule_reaches_a_configured_workspace_past_the_creation_cap() {
        let (mut wm, _) = manager(vec![window(1, "Editor")]);
        // What a `monitors` entry with twelve workspaces leaves behind.
        wm.core
            .monitors_mut()
            .get_mut(0)
            .unwrap()
            .ensure_workspaces(12);
        let rule = |workspace| Command::WorkspaceRule {
            identifier: mochi_client::RuleIdentifier::Exe,
            id: "Mail.exe".into(),
            monitor: 0,
            workspace,
            initial_only: false,
            matching_strategy: mochi_client::MatchingStrategy::Equals,
        };
        let (response, _) = wm.handle_command(rule(10));
        assert_eq!(response, Response::Ok, "focus-workspace 10 works here");

        let mut mail = window(7, "Inbox");
        mail.exe = "Mail.exe".into();
        wm.manage(&mail);
        assert_eq!(wm.state().locate_window(WindowId(7)), Some((0, 10)));

        // Past the configured twelve the cap holds as before.
        let (response, _) = wm.handle_command(rule(12));
        assert!(response.error_message().is_some());
        assert_eq!(wm.workspace_rules.len(), 1);
    }

    #[test]
    fn restore_windows_gives_back_a_window_nothing_accounts_for() {
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);

        // A window off screen with no entry in the model to explain it: the
        // shape of every bug that loses one, whatever the cause was.
        wm.hidden
            .lock()
            .unwrap()
            .hide(Hwnd(99), HidingBehaviour::Cloak);

        let (response, _) = wm.handle_command(Command::RestoreWindows);
        assert_eq!(response, Response::Ok);
        assert!(
            platform.cloaks.lock().unwrap().contains(&(Hwnd(99), false)),
            "the stranded window was left off screen"
        );
        assert!(!wm.hidden.lock().unwrap().contains(Hwnd(99)));
    }

    #[test]
    fn restore_windows_says_so_when_a_window_stays_off_screen() {
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);
        wm.hidden
            .lock()
            .unwrap()
            .hide(Hwnd(99), HidingBehaviour::Cloak);
        platform.windows.lock().unwrap().push(WindowInfo {
            cloaked: true,
            ..window(99, "Lost")
        });
        platform.cannot_be_restored(Hwnd(99));

        let (response, _) = wm.handle_command(Command::RestoreWindows);
        assert_eq!(
            response,
            Response::error("1 window could not be brought back")
        );
        assert!(wm.hidden.lock().unwrap().contains(Hwnd(99)));
    }

    #[test]
    fn restore_windows_gives_back_what_it_can_and_counts_the_rest() {
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);
        for hwnd in [Hwnd(97), Hwnd(98), Hwnd(99)] {
            wm.hidden.lock().unwrap().hide(hwnd, HidingBehaviour::Cloak);
        }
        for (hwnd, title) in [(98, "Lost"), (99, "Also lost")] {
            platform.windows.lock().unwrap().push(WindowInfo {
                cloaked: true,
                ..window(hwnd, title)
            });
            platform.cannot_be_restored(Hwnd(hwnd));
        }

        let (response, _) = wm.handle_command(Command::RestoreWindows);
        assert_eq!(
            response,
            Response::error("2 windows could not be brought back")
        );
        assert!(platform.cloaks.lock().unwrap().contains(&(Hwnd(97), false)));
        assert!(!wm.hidden.lock().unwrap().contains(Hwnd(97)));
        assert!(wm.hidden.lock().unwrap().contains(Hwnd(98)));
        assert!(wm.hidden.lock().unwrap().contains(Hwnd(99)));
    }

    #[test]
    fn restore_windows_does_not_count_a_window_that_was_closed() {
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);
        // Still written down as hidden, but the window is gone, so its handle refuses the uncloak.
        wm.hidden
            .lock()
            .unwrap()
            .hide(Hwnd(99), HidingBehaviour::Cloak);
        platform.cannot_be_restored(Hwnd(99));

        let (response, _) = wm.handle_command(Command::RestoreWindows);
        assert_eq!(response, Response::Ok);
    }

    #[test]
    fn restore_windows_leaves_a_hidden_workspace_where_it_is() {
        let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Browser")]);
        // Both windows are on workspace 0; moving to another workspace hides
        // them legitimately, and the record says so.
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        assert!(wm.hidden.lock().unwrap().contains(Hwnd(1)));

        let before = platform.cloaks.lock().unwrap().len();
        let (response, _) = wm.handle_command(Command::RestoreWindows);
        assert_eq!(response, Response::Ok);
        assert_eq!(
            platform.cloaks.lock().unwrap().len(),
            before,
            "a rescue that drags every hidden workspace back on screen is not \
             a rescue"
        );
        assert!(wm.hidden.lock().unwrap().contains(Hwnd(1)));
    }

    #[test]
    fn stacking_the_whole_workspace_shows_one_window_and_unstacking_gives_them_back() {
        let (mut wm, _) = manager(vec![window(1, "One"), window(2, "Two"), window(3, "Three")]);
        let (response, _) = wm.handle_command(Command::StackAll);
        assert_eq!(response, Response::Ok);
        assert_eq!(wm.state().workspace(0, 0).unwrap().containers().len(), 1);

        let (response, _) = wm.handle_command(Command::UnstackAll);
        assert_eq!(response, Response::Ok);
        assert_eq!(wm.state().workspace(0, 0).unwrap().containers().len(), 3);
    }

    #[test]
    fn a_float_rule_added_at_runtime_takes_the_window_out_of_the_layout() {
        let (mut wm, _) = manager(vec![window(1, "One"), window(2, "Two")]);
        wm.handle_command(Command::FloatRule {
            identifier: mochi_client::RuleIdentifier::Title,
            id: "Two".into(),
            matching_strategy: mochi_client::MatchingStrategy::Equals,
        });
        let workspace = wm.state().workspace(0, 0).unwrap();
        assert_eq!(workspace.containers().len(), 1);
        assert_eq!(workspace.floating_windows().len(), 1);
    }

    #[test]
    fn why_says_a_floating_window_floats() {
        let (mut wm, _) = manager(vec![window(1, "One"), window(2, "Two")]);
        wm.handle_command(Command::FloatRule {
            identifier: mochi_client::RuleIdentifier::Title,
            id: "Two".into(),
            matching_strategy: mochi_client::MatchingStrategy::Equals,
        });
        let ask = |wm: &mut WindowManager, hwnd| {
            wm.foreground = Some(Hwnd(hwnd));
            let (Response::Why { why }, _) = wm.handle_command(Command::Why) else {
                panic!("why did not answer with an explanation");
            };
            why
        };
        let why = ask(&mut wm, 2);
        assert_eq!(why["managed"], true);
        assert_eq!(why["floating"], true, "{why}");
        let why = ask(&mut wm, 1);
        assert_eq!(why["managed"], true);
        assert!(why.get("floating").is_none(), "{why}");
    }

    #[test]
    fn why_says_when_the_window_is_not_being_tiled_after_all() {
        let (mut wm, _) = manager(vec![window(1, "One")]);
        wm.foreground = Some(Hwnd(1));
        let ask = |wm: &mut WindowManager| {
            let (Response::Why { why }, _) = wm.handle_command(Command::Why) else {
                panic!("why did not answer with an explanation");
            };
            why
        };
        let why = ask(&mut wm);
        assert!(
            why.get("tile").is_none() && why.get("paused").is_none(),
            "{why}"
        );

        wm.handle_command(Command::ToggleTiling);
        let why = ask(&mut wm);
        assert_eq!(why["managed"], true);
        assert_eq!(why["tile"], false, "{why}");
        assert!(why.get("paused").is_none(), "{why}");

        wm.handle_command(Command::ToggleTiling);
        wm.handle_command(Command::TogglePause);
        let why = ask(&mut wm);
        assert_eq!(why["managed"], true);
        assert_eq!(why["paused"], true, "{why}");
        assert!(why.get("tile").is_none(), "{why}");

        wm.handle_command(Command::TogglePause);
        let why = ask(&mut wm);
        assert!(
            why.get("tile").is_none() && why.get("paused").is_none(),
            "{why}"
        );
    }

    #[test]
    fn padding_commands_reach_the_workspace_and_retile() {
        let (mut wm, platform) = manager(vec![window(1, "One")]);
        let before = platform.last_placements()[0].1;
        wm.handle_command(Command::WorkspacePadding {
            monitor: 0,
            workspace: 0,
            size: 100,
        });
        let after = platform.last_placements()[0].1;
        assert_eq!(
            wm.state().workspace(0, 0).unwrap().workspace_padding,
            Some(100)
        );
        assert_eq!(Some(after), wm.state().rect_for_window(WindowId(1)));
        assert!(after.width() < before.width(), "{before:?} then {after:?}");
        assert!(after.left > before.left, "{before:?} then {after:?}");
        assert!(
            !wm.handle_command(Command::WorkspacePadding {
                monitor: 9,
                workspace: 0,
                size: 10,
            })
            .0
            .is_ok()
        );
    }

    #[test]
    fn padding_while_paused_is_refused_and_left_as_it_was() {
        let (mut wm, platform) = manager(vec![window(1, "One")]);
        let before = wm.state().workspace(0, 0).unwrap().workspace_padding;
        wm.handle_command(Command::TogglePause);

        let (response, _) = wm.handle_command(Command::WorkspacePadding {
            monitor: 0,
            workspace: 0,
            size: 100,
        });
        assert_eq!(response, Response::error(PAUSED));
        assert_eq!(
            wm.state().workspace(0, 0).unwrap().workspace_padding,
            before
        );

        let placed = platform.last_placements()[0].1;
        wm.handle_command(Command::TogglePause);
        assert_eq!(
            wm.state().workspace(0, 0).unwrap().workspace_padding,
            before,
            "the padding came back at unpause"
        );
        assert_eq!(platform.last_placements()[0].1, placed);
    }

    #[test]
    fn manage_while_paused_is_refused_and_queues_nothing() {
        let (mut wm, _) = manager(vec![window(1, "One"), window(2, "Two")]);
        wm.foreground = Some(Hwnd(2));
        assert_eq!(wm.handle_command(Command::Unmanage).0, Response::Ok);
        wm.handle_command(Command::TogglePause);
        wm.foreground = Some(Hwnd(2));
        let announced = manage_events(&wm);

        let (response, _) = wm.handle_command(Command::Manage);
        assert_eq!(response, Response::error(PAUSED));
        assert_eq!(manage_events(&wm), announced);
        assert!(wm.state().pending_windows.is_empty());

        wm.handle_command(Command::TogglePause);
        assert!(!wm.state().is_managed(WindowId(2)));
    }

    #[test]
    fn unmanage_drops_the_foreground_window_and_manage_takes_it_back() {
        let (mut wm, _) = manager(vec![window(1, "One"), window(2, "Two")]);
        wm.foreground = Some(Hwnd(1));

        assert_eq!(wm.handle_command(Command::Unmanage).0, Response::Ok);
        assert_eq!(wm.state().all_window_ids().count(), 1);
        assert!(!wm.state().is_managed(WindowId(1)));

        // Dropping a window moves the focus, so point `manage` back at it.
        wm.foreground = Some(Hwnd(1));
        assert_eq!(wm.handle_command(Command::Manage).0, Response::Ok);
        assert_eq!(wm.state().all_window_ids().count(), 2);
    }

    /// The `manage` notifications sent so far.
    fn manage_events(wm: &WindowManager) -> usize {
        wm.sent
            .lock()
            .unwrap()
            .iter()
            .filter(|event| matches!(event, NotificationEvent::Manage { .. }))
            .count()
    }

    #[test]
    fn manage_refuses_the_taskbar_and_every_window_nothing_could_tile() {
        let taskbar = WindowInfo {
            class: "Shell_TrayWnd".into(),
            exe: "explorer.exe".into(),
            ..window(2, "")
        };
        let (mut wm, platform) = manager(vec![window(1, "One"), taskbar]);
        assert!(!wm.state().is_managed(window_id(Hwnd(2))));
        platform.clear_history();
        wm.foreground = Some(Hwnd(2));
        let announced = manage_events(&wm);

        let (response, _) = wm.handle_command(Command::Manage);
        assert!(response.error_message().is_some(), "{response:?}");
        assert!(!wm.state().is_managed(window_id(Hwnd(2))));
        assert!(platform.rect_of(Hwnd(2)).is_none(), "the taskbar was moved");
        assert_eq!(manage_events(&wm), announced);
    }

    #[test]
    fn manage_says_so_when_an_ignore_rule_keeps_the_window_out() {
        let (mut wm, _) = manager(vec![window(1, "One"), window(2, "Two")]);
        let (response, _) = wm.handle_command(Command::IgnoreRule {
            identifier: mochi_client::RuleIdentifier::Title,
            id: "Two".into(),
            matching_strategy: mochi_client::MatchingStrategy::Equals,
        });
        assert!(response.is_ok());
        assert!(!wm.state().is_managed(window_id(Hwnd(2))));
        wm.foreground = Some(Hwnd(2));
        let announced = manage_events(&wm);

        let (response, _) = wm.handle_command(Command::Manage);
        assert!(
            response.error_message().is_some(),
            "manage answered ok and left the window out"
        );
        assert!(!wm.state().is_managed(window_id(Hwnd(2))));
        assert_eq!(
            manage_events(&wm),
            announced,
            "a bar was told the window is managed"
        );
    }

    #[test]
    fn manage_leaves_a_scratchpad_window_to_its_scratchpad() {
        let (mut wm, _) = scratch_manager(vec![
            process_window(1, "Editor", 10),
            process_window(2, "scratch", 20),
        ]);
        assert_eq!(toggle(&mut wm), Response::Ok);
        assert_eq!(wm.scratchpad_holding(Hwnd(2)), Some(0));
        wm.foreground = Some(Hwnd(2));

        let (response, _) = wm.handle_command(Command::Manage);
        assert!(response.error_message().is_some(), "{response:?}");
        assert!(
            !wm.state().is_managed(window_id(Hwnd(2))),
            "the scratchpad window took a tile it will be hidden from"
        );
        assert_eq!(wm.scratchpad_holding(Hwnd(2)), Some(0));
    }

    #[test]
    fn manage_keeps_to_the_classes_named_with_manage_class() {
        let (mut wm, platform) = manager(vec![window(1, "One"), window(2, "Two")]);
        wm.foreground = Some(Hwnd(2));
        assert_eq!(wm.handle_command(Command::Unmanage).0, Response::Ok);
        wm.manage_classes = vec!["MochiTestWindow".into()];
        platform.clear_history();
        wm.foreground = Some(Hwnd(2));

        let (response, _) = wm.handle_command(Command::Manage);
        assert!(response.error_message().is_some(), "{response:?}");
        assert!(!wm.state().is_managed(window_id(Hwnd(2))));
        assert!(platform.rect_of(Hwnd(2)).is_none());
    }

    #[test]
    fn an_unmanaged_window_stays_out_when_it_is_focused_or_renamed() {
        let (mut wm, _) = manager(vec![window(1, "One"), window(2, "Two")]);
        wm.foreground = Some(Hwnd(2));
        assert_eq!(wm.handle_command(Command::Unmanage).0, Response::Ok);

        wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(2));
        wm.on_window_event(WindowEventKind::NameChange, Hwnd(2));
        assert!(
            !wm.state().is_managed(window_id(Hwnd(2))),
            "unmanage lasted only until the window was next focused"
        );
    }

    #[test]
    fn an_unmanaged_window_stays_out_across_a_pause() {
        let (mut wm, _) = manager(vec![window(1, "One"), window(2, "Two")]);
        wm.foreground = Some(Hwnd(2));
        assert_eq!(wm.handle_command(Command::Unmanage).0, Response::Ok);

        wm.handle_command(Command::TogglePause);
        wm.handle_command(Command::TogglePause);
        assert!(!wm.state().is_paused);
        assert!(!wm.state().is_managed(window_id(Hwnd(2))));
    }

    #[test]
    fn manage_and_a_new_window_on_the_same_handle_end_an_unmanage() {
        let (mut wm, platform) = manager(vec![window(1, "One"), window(2, "Two")]);
        wm.foreground = Some(Hwnd(2));
        assert_eq!(wm.handle_command(Command::Unmanage).0, Response::Ok);
        wm.foreground = Some(Hwnd(2));
        assert_eq!(wm.handle_command(Command::Manage).0, Response::Ok);
        // Taken back, it comes back after a cloak like any other window.
        set_fake_cloaked(&platform, Hwnd(2), true);
        wm.on_window_event(WindowEventKind::Cloaked, Hwnd(2));
        assert!(!wm.state().is_managed(window_id(Hwnd(2))));
        set_fake_cloaked(&platform, Hwnd(2), false);
        wm.on_window_event(WindowEventKind::Uncloaked, Hwnd(2));
        assert!(wm.state().is_managed(window_id(Hwnd(2))));

        wm.foreground = Some(Hwnd(2));
        assert_eq!(wm.handle_command(Command::Unmanage).0, Response::Ok);
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(2));
        assert!(!wm.state().is_managed(window_id(Hwnd(2))));

        // Windows hands the value of a closed window to the next one.
        wm.on_window_event(WindowEventKind::Destroyed, Hwnd(2));
        wm.on_window_event(WindowEventKind::Created, Hwnd(2));
        assert!(wm.state().is_managed(window_id(Hwnd(2))));
    }

    #[test]
    fn a_cancelled_session_end_takes_the_other_workspaces_off_screen_again() {
        let (mut wm, platform) = manager(vec![window(1, "One"), window(2, "Two")]);
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        assert_eq!(wm.hidden().lock().unwrap().len(), 2);

        // WM_QUERYENDSESSION: the hidden window puts every window back.
        restore(platform.as_ref(), &wm.hidden());
        assert!(wm.hidden().lock().unwrap().is_empty());

        // WM_ENDSESSION with wparam 0: something cancelled the session end.
        platform.cloaks.lock().unwrap().clear();
        wm.on_event(Event::SessionEndCancelled);

        assert_eq!(
            wm.hidden().lock().unwrap().len(),
            2,
            "the windows of the workspace nobody is looking at stayed on screen"
        );
        assert!(platform.cloaks.lock().unwrap().iter().all(|(_, on)| *on));
    }

    #[test]
    fn the_restore_hook_puts_back_everything_that_was_hidden() {
        let (mut wm, platform) = manager(vec![window(1, "One"), window(2, "Two")]);
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        assert_eq!(wm.hidden().lock().unwrap().len(), 2);

        platform.cloaks.lock().unwrap().clear();
        // The body of the hook, without touching the process-wide slot that
        // the safety tests own.
        restore(platform.as_ref(), &wm.hidden());

        let uncloaked: Vec<_> = platform.cloaks.lock().unwrap().clone();
        assert_eq!(uncloaked.len(), 2);
        assert!(uncloaked.iter().all(|(_, on)| !*on));
        assert!(wm.hidden().lock().unwrap().is_empty());
        // Idempotent: a second pass has nothing left to do.
        restore(platform.as_ref(), &wm.hidden());
        assert_eq!(platform.cloaks.lock().unwrap().len(), 2);
    }

    #[test]
    fn restore_lets_go_of_a_window_it_will_never_get_back() {
        // Mochi hid this while it had the rights to and no longer has them, so
        // the call is refused now and at every stop and start after. Writing
        // it back into the record only guarantees the same error forever and
        // buries the one window the user has to rescue by hand.
        let mut out_of_reach = window(2, "Two");
        out_of_reach.exe = String::new();
        let (mut wm, platform) = manager(vec![window(1, "One"), out_of_reach]);
        platform.unrestorable.lock().unwrap().push(Hwnd(2));
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        assert_eq!(wm.hidden().lock().unwrap().len(), 2);

        restore(platform.as_ref(), &wm.hidden());

        assert!(
            wm.hidden().lock().unwrap().is_empty(),
            "a window that can never be restored was written down again"
        );
    }

    #[test]
    fn a_window_no_cloak_can_reach_is_hidden_instead() {
        let (mut wm, platform) = manager(vec![window(1, "One"), window(2, "Two")]);
        platform.no_view.lock().unwrap().push(Hwnd(2));
        wm.handle_command(Command::FocusWorkspace { index: 1 });

        assert!(
            platform
                .shows
                .lock()
                .unwrap()
                .contains(&(Hwnd(2), ShowState::Hide))
        );
        assert_eq!(
            wm.hidden().lock().unwrap().behaviour_of(Hwnd(2)),
            Some(HidingBehaviour::Hide)
        );
    }

    #[test]
    fn a_window_whose_shell_is_away_is_hidden_instead() {
        let (mut wm, platform) = manager(vec![window(1, "One"), window(2, "Two")]);
        platform.shell_away.lock().unwrap().push(Hwnd(2));
        wm.handle_command(Command::FocusWorkspace { index: 1 });

        assert!(
            platform
                .shows
                .lock()
                .unwrap()
                .contains(&(Hwnd(2), ShowState::Hide)),
            "a cloak the shell could not make left the window on screen"
        );
        assert_eq!(
            wm.hidden().lock().unwrap().behaviour_of(Hwnd(2)),
            Some(HidingBehaviour::Hide)
        );
    }

    #[test]
    fn unmanaging_a_window_that_will_not_uncloak_keeps_it_in_the_record() {
        let (mut wm, platform) = manager(vec![window(1, "One"), window(2, "Two")]);
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        assert_eq!(
            wm.hidden().lock().unwrap().behaviour_of(Hwnd(2)),
            Some(HidingBehaviour::Cloak)
        );
        platform.unrestorable.lock().unwrap().push(Hwnd(2));

        wm.unmanage(Hwnd(2), "a rule now ignores it");

        assert!(!wm.state().is_managed(WindowId(2)));
        assert!(
            record(&wm.hidden).contains(Hwnd(2)),
            "a window still cloaked was dropped from the record restore-windows reads"
        );
    }

    #[test]
    fn restore_keeps_a_window_the_shell_could_not_uncloak_yet() {
        let (mut wm, platform) = manager(vec![window(1, "One"), window(2, "Two")]);
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        assert_eq!(
            wm.hidden().lock().unwrap().behaviour_of(Hwnd(2)),
            Some(HidingBehaviour::Cloak)
        );
        platform.shell_away.lock().unwrap().push(Hwnd(2));

        restore(platform.as_ref(), &wm.hidden());

        assert_eq!(
            wm.hidden().lock().unwrap().behaviour_of(Hwnd(2)),
            Some(HidingBehaviour::Cloak),
            "a window still cloaked was let go after the shell failed once"
        );
    }

    #[test]
    fn the_warning_for_a_window_it_lets_go_reads_as_one_line() {
        #[derive(Clone, Default)]
        struct Log(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let log = Log::default();
        let sink = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || sink.clone())
            .finish();

        let mut out_of_reach = window(2, "Two");
        out_of_reach.exe = String::new();
        let (mut wm, platform) = manager(vec![window(1, "One"), out_of_reach]);
        platform.unrestorable.lock().unwrap().push(Hwnd(2));
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        tracing::subscriber::with_default(subscriber, || restore(platform.as_ref(), &wm.hidden()));

        let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert!(
            text.contains("put it back, because the window now outranks it. Bring it back from the taskbar or with alt+tab."),
            "{text}"
        );
    }

    #[test]
    fn hiding_with_minimize_restores_with_a_show_call() {
        let (mut wm, platform) = manager(vec![window(1, "One"), window(2, "Two")]);
        wm.core.window_hiding_behaviour = HidingBehaviour::Minimize;
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        assert!(
            platform
                .shows
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, state)| *state == ShowState::Minimize)
                .count()
                >= 2
        );

        wm.handle_command(Command::FocusWorkspace { index: 0 });
        assert!(
            platform
                .shows
                .lock()
                .unwrap()
                .iter()
                .any(|(_, state)| *state == ShowState::Restore)
        );
    }

    #[test]
    fn boolean_is_the_command_line_spelling() {
        assert!(boolean(BooleanState::Enable));
        assert!(!boolean(BooleanState::Disable));
    }

    /// A window that is cloaked when the daemon starts.
    fn cloaked_window(hwnd: isize, title: &str, class: &str) -> WindowInfo {
        WindowInfo {
            class: class.into(),
            cloaked: true,
            ..window(hwnd, title)
        }
    }

    #[test]
    fn a_cloaked_window_a_dead_session_left_behind_is_given_back() {
        let (_wm, platform) = manager(vec![cloaked_window(1, "Editor", "Chrome_WidgetWin_1")]);
        assert!(
            platform.cloaks.lock().unwrap().contains(&(Hwnd(1), false)),
            "a cloaked ordinary window is the signature of a killed session"
        );
    }

    #[test]
    fn a_suspended_uwp_window_is_left_cloaked() {
        let (_wm, platform) = manager(vec![cloaked_window(1, "Settings", FRAME_WINDOW_CLASS)]);
        assert!(
            platform.cloaks.lock().unwrap().is_empty(),
            "Windows cloaks suspended UWP apps itself, uncloaking them puts closed apps back on screen"
        );
    }

    #[test]
    fn a_window_that_cannot_be_moved_does_not_stop_the_others() {
        let (mut wm, platform) = manager(vec![
            window(1, "One"),
            window(2, "Elevated"),
            window(3, "Three"),
        ]);
        platform.refuse(Hwnd(2));
        platform.clear_history();

        wm.handle_command(Command::Retile);

        assert_eq!(
            wm.state().all_window_ids().count(),
            3,
            "a window Mochi cannot move is still a window it manages"
        );
        assert!(
            platform.rect_of(Hwnd(1)).is_some() && platform.rect_of(Hwnd(3)).is_some(),
            "the windows that can move still moved"
        );
        assert!(
            platform.rect_of(Hwnd(2)).is_none(),
            "the refused window was reported, not moved"
        );
    }

    #[test]
    fn a_window_moved_to_the_other_screen_is_placed_on_it() {
        let (mut wm, platform) = manager_on(
            vec![window(1, "One"), window(2, "Two")],
            vec![main_screen(), portrait_screen()],
        );
        assert_eq!(wm.state().monitors().len(), 2);
        let moved = wm
            .state()
            .focused_window_id()
            .map(handle)
            .expect("nothing is focused");

        assert_eq!(
            wm.handle_command(Command::MoveToMonitor { index: 1 }).0,
            Response::Ok
        );

        assert_eq!(wm.state().workspace(1, 0).unwrap().containers().len(), 1);
        assert_eq!(wm.state().workspace(0, 0).unwrap().containers().len(), 1);
        assert_eq!(wm.state().focused_monitor_idx(), 1, "the focus follows");
        let rect = platform
            .rect_of(moved)
            .expect("the window was never placed");
        assert!(
            portrait_screen().work_area.contains_rect(&rect),
            "{rect:?} is not inside the portrait screen"
        );
    }

    #[test]
    fn focus_and_cycle_walk_the_monitor_ring() {
        let (mut wm, _) = manager_on(
            vec![window(1, "One")],
            vec![main_screen(), portrait_screen()],
        );
        assert_eq!(wm.state().focused_monitor_idx(), 0);

        wm.handle_command(Command::FocusMonitor { index: 1 });
        assert_eq!(wm.state().focused_monitor_idx(), 1);

        wm.handle_command(Command::CycleMonitor {
            direction: mochi_client::CycleDirection::Next,
        });
        assert_eq!(wm.state().focused_monitor_idx(), 0, "the ring wraps");
    }

    #[test]
    fn a_screen_that_is_unplugged_hands_its_windows_back_and_retiles_them() {
        let (mut wm, platform) = manager_on(
            vec![window(1, "One"), window(2, "Two")],
            vec![main_screen(), portrait_screen()],
        );
        let moved = wm
            .state()
            .focused_window_id()
            .map(handle)
            .expect("nothing is focused");
        wm.handle_command(Command::MoveToMonitor { index: 1 });

        platform.set_monitors(vec![main_screen()]);
        wm.on_monitor_event(MonitorEventKind::DisplayChange);

        assert_eq!(wm.state().monitors().len(), 1);
        assert_eq!(
            wm.state().all_window_ids().count(),
            2,
            "a window may never disappear with the screen it was on"
        );
        assert_eq!(wm.state().workspace(0, 0).unwrap().containers().len(), 2);
        let rect = platform
            .rect_of(moved)
            .expect("the window was never replaced");
        assert!(
            main_screen().work_area.contains_rect(&rect),
            "{rect:?} is off the only screen that is left"
        );
    }

    #[test]
    fn an_empty_enumeration_does_not_lose_the_windows() {
        let (mut wm, platform) = manager_on(
            vec![window(1, "One"), window(2, "Two")],
            vec![main_screen(), portrait_screen()],
        );

        // A mode switch can make every handle fail to read, which the platform
        // reports as an empty list rather than an error.
        platform.set_monitors(vec![]);
        wm.on_monitor_event(MonitorEventKind::DisplayChange);

        assert_eq!(
            wm.state().monitors().len(),
            2,
            "the monitor ring was torn down on an empty enumeration"
        );
        assert_eq!(
            wm.state().all_window_ids().count(),
            2,
            "the managed windows left the model and could never be shown again"
        );
    }

    #[test]
    fn a_screen_that_comes_back_can_be_moved_to_again() {
        let (mut wm, platform) = manager_on(
            vec![window(1, "One"), window(2, "Two")],
            vec![main_screen(), portrait_screen()],
        );
        platform.set_monitors(vec![main_screen()]);
        wm.on_monitor_event(MonitorEventKind::DisplayChange);
        assert_eq!(wm.state().monitors().len(), 1);

        platform.set_monitors(vec![main_screen(), portrait_screen()]);
        wm.on_monitor_event(MonitorEventKind::DisplayChange);
        assert_eq!(wm.state().monitors().len(), 2);
        assert_eq!(
            wm.state().all_window_ids().count(),
            2,
            "the windows stay where the unplug left them"
        );

        let moved = wm
            .state()
            .focused_window_id()
            .map(handle)
            .expect("nothing is focused");
        assert_eq!(
            wm.handle_command(Command::MoveToMonitor { index: 1 }).0,
            Response::Ok
        );
        let rect = platform
            .rect_of(moved)
            .expect("the window was never placed");
        assert!(
            portrait_screen().work_area.contains_rect(&rect),
            "{rect:?} is not inside the screen that came back"
        );
    }

    fn desk_changes(wm: &mut WindowManager, platform: &FakePlatform, screens: &[MonitorInfo]) {
        platform.set_monitors(screens.to_vec());
        wm.on_monitor_event(MonitorEventKind::DisplayChange);
    }

    /// The stacks on a workspace of the screen with this rectangle.
    fn stacks_on(wm: &WindowManager, screen: &MonitorInfo, workspace: usize) -> Vec<Vec<Hwnd>> {
        let at = wm
            .state()
            .monitors()
            .position(|m| m.size == screen.size)
            .expect("the screen is not there");
        wm.state()
            .workspace(at, workspace)
            .unwrap()
            .containers()
            .iter()
            .map(|c| c.window_ids().map(handle).collect())
            .collect()
    }

    fn floats_on(wm: &WindowManager, screen: &MonitorInfo) -> Vec<Hwnd> {
        let at = wm
            .state()
            .monitors()
            .position(|m| m.size == screen.size)
            .expect("the screen is not there");
        let floats = wm.state().workspace(at, 0).unwrap().floating_windows();
        floats.iter().map(|w| handle(w.id)).collect()
    }

    fn floats_by_hand(wm: &mut WindowManager, hwnd: isize) {
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(hwnd));
        wm.handle_command(Command::ToggleFloat);
        assert!(wm.is_floating(WindowId(hwnd)));
    }

    /// An editor on the main screen. On the portrait one a stack of two, a tile
    /// and a floating window, and one more on its second workspace.
    fn full_desk() -> (WindowManager, Arc<FakePlatform>) {
        let (mut wm, platform) = manager_on(
            vec![window(1, "Editor")],
            vec![main_screen(), portrait_screen()],
        );
        wm.handle_command(Command::FocusMonitor { index: 1 });
        let opens = |wm: &mut WindowManager, hwnd: isize| {
            let info = window_on_portrait(hwnd, "On the portrait screen");
            platform.windows.lock().unwrap().push(info.clone());
            wm.manage(&info);
        };
        for hwnd in [3, 4] {
            opens(&mut wm, hwnd);
        }
        wm.handle_command(Command::StackAll);
        opens(&mut wm, 5);
        opens(&mut wm, 6);
        floats_by_hand(&mut wm, 6);
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        opens(&mut wm, 7);
        wm.handle_command(Command::FocusWorkspace { index: 0 });
        wm.handle_command(Command::FocusMonitor { index: 0 });
        assert_desk(&wm);
        (wm, platform)
    }

    fn assert_desk(wm: &WindowManager) {
        let h = |ids: &[isize]| ids.iter().map(|id| Hwnd(*id)).collect::<Vec<_>>();
        let portrait = portrait_screen();
        assert_eq!(stacks_on(wm, &main_screen(), 0), [h(&[1])]);
        assert_eq!(stacks_on(wm, &portrait, 0), [h(&[3, 4]), h(&[5])]);
        assert_eq!(floats_on(wm, &portrait), h(&[6]));
        assert_eq!(stacks_on(wm, &portrait, 1), [h(&[7])]);
        assert_eq!(
            wm.state().focused_monitor().unwrap().size,
            main_screen().size
        );
    }

    #[test]
    fn a_returning_screen_gets_back_the_windows_it_lost() {
        let (mut wm, platform) = full_desk();
        // Twice: what came back is what goes away again.
        for _ in 0..2 {
            desk_changes(&mut wm, &platform, &[main_screen()]);
            assert_eq!(wm.state().all_window_ids().count(), 6);
            desk_changes(&mut wm, &platform, &[main_screen(), portrait_screen()]);
            assert_desk(&wm);
        }
        let area = portrait_screen().work_area;
        assert!(area.contains_rect(&platform.rect_of(Hwnd(5)).unwrap()));
        assert!(record(&wm.hidden).contains(Hwnd(7)));
    }

    #[test]
    fn screens_that_sleep_and_wake_one_by_one_keep_their_windows() {
        let (mut wm, platform) = full_desk();
        for (last, first) in [
            (main_screen(), portrait_screen()),
            (main_screen(), main_screen()),
            (portrait_screen(), main_screen()),
            (portrait_screen(), portrait_screen()),
        ] {
            desk_changes(&mut wm, &platform, &[last]);
            desk_changes(&mut wm, &platform, &[]);
            desk_changes(&mut wm, &platform, &[first]);
            desk_changes(&mut wm, &platform, &[portrait_screen(), main_screen()]);
            wm.handle_command(Command::FocusMonitor { index: 1 });
            assert_desk(&wm);
        }
    }

    #[test]
    fn a_stand_in_screen_during_sleep_keeps_nothing() {
        let stand_in = |name: &str| MonitorInfo {
            id: MonitorId(9),
            device_name: name.into(),
            device_description: String::new(),
            size: Rect::new(0, 0, 1024, 768),
            work_area: Rect::new(0, 0, 1024, 768),
            dpi: 96,
            primary: true,
        };
        for name in ["WinDisc", r"\\.\DISPLAY1", r"\\.\DISPLAY2"] {
            let (mut wm, platform) = full_desk();
            desk_changes(&mut wm, &platform, &[stand_in(name)]);
            assert_eq!(wm.state().all_window_ids().count(), 6);
            desk_changes(&mut wm, &platform, &[main_screen(), portrait_screen()]);
            wm.handle_command(Command::FocusMonitor { index: 0 });
            assert_desk(&wm);
        }
    }

    #[test]
    fn the_screen_left_over_when_a_lid_closes_is_known_again() {
        // Alone it is the first screen, under a new handle and maybe the name
        // of the one that is gone.
        for name in [r"\\.\DISPLAY1", r"\\.\DISPLAY5"] {
            let (mut wm, platform) = full_desk();
            let alone = |id| MonitorInfo {
                id: MonitorId(id),
                device_name: name.into(),
                size: Rect::new(0, 0, 1080, 1920),
                work_area: Rect::new(0, 0, 1080, 1920),
                primary: true,
                ..portrait_screen()
            };
            desk_changes(&mut wm, &platform, &[alone(2)]);
            desk_changes(&mut wm, &platform, &[alone(7)]);
            desk_changes(&mut wm, &platform, &[main_screen(), portrait_screen()]);
            wm.handle_command(Command::FocusMonitor { index: 0 });
            assert_desk(&wm);
        }
    }

    #[test]
    fn a_lost_screen_is_known_by_its_place_and_elsewhere_by_its_model() {
        let smaller = MonitorInfo {
            size: Rect::new(3840, 0, 4560, 1280),
            work_area: Rect::new(3840, 0, 4560, 1280),
            ..portrait_screen()
        };
        let other = MonitorInfo {
            device_description: "Another model".into(),
            ..smaller.clone()
        };
        let (mut wm, platform) = full_desk();
        desk_changes(&mut wm, &platform, &[main_screen()]);
        desk_changes(&mut wm, &platform, &[main_screen(), other.clone()]);
        assert!(stacks_on(&wm, &other, 0).is_empty());
        assert_eq!(wm.state().all_window_ids().count(), 6);

        let (mut wm, platform) = full_desk();
        desk_changes(&mut wm, &platform, &[main_screen()]);
        desk_changes(&mut wm, &platform, &[main_screen(), smaller.clone()]);
        let stacks = stacks_on(&wm, &smaller, 0);
        assert_eq!(stacks, [vec![Hwnd(3), Hwnd(4)], vec![Hwnd(5)]]);

        // Of the same size but another model, in another place: a stranger.
        let stranger = MonitorInfo {
            device_name: r"\\.\DISPLAY3".into(),
            device_description: "Another model".into(),
            size: Rect::new(-1080, 0, 0, 1920),
            work_area: Rect::new(-1080, 0, 0, 1920),
            ..portrait_screen()
        };
        let (mut wm, platform) = full_desk();
        desk_changes(&mut wm, &platform, &[main_screen()]);
        desk_changes(&mut wm, &platform, &[main_screen(), stranger.clone()]);
        assert!(stacks_on(&wm, &stranger, 0).is_empty());

        // Another model that stands exactly where the lost one stood takes its
        // part. Windows can name one screen differently after it slept.
        let successor = MonitorInfo {
            device_description: "Another model".into(),
            ..portrait_screen()
        };
        let (mut wm, platform) = full_desk();
        desk_changes(&mut wm, &platform, &[main_screen()]);
        desk_changes(&mut wm, &platform, &[main_screen(), successor]);
        assert_desk(&wm);
    }

    /// The left-over portrait screen stands at the origin as the first one while
    /// the main screen is away, and Windows puts the two back in steps.
    #[test]
    fn a_main_screen_that_drops_out_gets_its_windows_back() {
        let at = |of: MonitorInfo, name: &str, left: i32, top: i32, primary: bool| {
            let (w, h) = (of.size.width(), of.size.height());
            let work = of.work_area.height();
            MonitorInfo {
                device_name: name.into(),
                size: Rect::new(left, top, left + w, top + h),
                work_area: Rect::new(left, top, left + w, top + work),
                primary,
                ..of
            }
        };
        let (d1, d2) = (r"\\.\DISPLAY1", r"\\.\DISPLAY2");
        let small = MonitorInfo {
            size: Rect::new(0, 0, 1024, 768),
            work_area: Rect::new(0, 0, 1024, 768),
            ..main_screen()
        };
        let bare = MonitorInfo {
            work_area: main_screen().size,
            ..main_screen()
        };
        let mut failed = Vec::new();
        for alone in [d1, d2] {
            let left = at(portrait_screen(), alone, 0, 0, true);
            let beside = if alone == d1 { d2 } else { d1 };
            for (step, between) in [
                ("at once", vec![]),
                ("taskbar later", vec![bare.clone(), portrait_screen()]),
                (
                    "first beside the portrait one",
                    vec![left.clone(), at(main_screen(), beside, 1080, 0, false)],
                ),
                (
                    "first at the origin, the portrait one still there by name",
                    vec![
                        at(main_screen(), beside, 0, 0, true),
                        at(portrait_screen(), alone, 3840, 0, false),
                    ],
                ),
                (
                    "first at a low resolution",
                    vec![small.clone(), at(portrait_screen(), d2, 1024, 0, false)],
                ),
            ] {
                let (mut wm, platform) = manager_on(
                    vec![window(1, "One"), window(2, "Two")],
                    vec![portrait_screen(), main_screen()],
                );
                let on = |wm: &WindowManager, screen: &MonitorInfo| {
                    let idx = wm.state().monitors().position(|m| m.size == screen.size);
                    let mut ids: Vec<isize> = idx
                        .and_then(|i| wm.state().workspace(i, 0).ok())
                        .map(|w| w.all_windows().map(|w| w.id.0).collect())
                        .unwrap_or_default();
                    ids.sort_unstable();
                    ids
                };
                let tall = window_on_portrait(3, "Three");
                platform.windows.lock().unwrap().push(tall.clone());
                wm.manage(&tall);
                assert_eq!(on(&wm, &main_screen()), [1, 2]);
                assert_eq!(on(&wm, &portrait_screen()), [3]);

                let mut change = |screens: Vec<MonitorInfo>| {
                    platform.set_monitors(screens);
                    wm.on_monitor_event(MonitorEventKind::DisplayChange);
                };
                change(vec![left.clone()]);
                change(vec![left.clone()]);
                if !between.is_empty() {
                    change(between.clone());
                    change(between);
                }
                change(vec![portrait_screen(), main_screen()]);
                change(vec![portrait_screen(), main_screen()]);
                let now = (on(&wm, &main_screen()), on(&wm, &portrait_screen()));
                if now != (vec![1, 2], vec![3]) {
                    failed.push(format!("{step}, alone as {alone}: {now:?}"));
                }
            }
        }
        assert!(failed.is_empty(), "{failed:#?}");
    }

    /// Both screens change at once, each to the resolution the other had.
    #[test]
    fn two_screens_that_trade_sizes_keep_their_own_windows() {
        let screen = |id: isize, left: i32, (w, h): (i32, i32)| {
            let area = Rect::new(left, 0, left + w, h);
            MonitorInfo {
                id: MonitorId(id),
                device_name: format!(r"\\.\DISPLAY{id}"),
                device_description: format!("Model {id}"),
                size: area,
                work_area: area,
                dpi: 96,
                primary: id == 1,
            }
        };
        let (small, large) = ((1920, 1080), (2560, 1440));
        let (mut wm, platform) = manager_on(
            vec![window(1, "One")],
            vec![screen(1, 0, small), screen(2, 1920, large)],
        );
        desk_changes(
            &mut wm,
            &platform,
            &[screen(1, 0, large), screen(2, 2560, small)],
        );
        assert_eq!(stacks_on(&wm, &screen(1, 0, large), 0), [vec![Hwnd(1)]]);
        assert!(stacks_on(&wm, &screen(2, 2560, small), 0).is_empty());
    }

    /// Restores window 7, which Windows puts on the main screen.
    fn restores_7_on(wm: &mut WindowManager, platform: &FakePlatform, main: isize) {
        alters(platform, 7, |w| {
            w.minimized = false;
            w.monitor = Some(MonitorId(main));
        });
        sends(wm, WindowEventKind::MinimizeEnd, 7);
    }

    #[test]
    fn a_window_sent_elsewhere_and_then_minimized_stays_there() {
        for by_command in [false, true] {
            for sent in [false, true] {
                let (mut wm, platform) = full_desk();
                desk_changes(&mut wm, &platform, &[main_screen()]);
                wm.handle_command(Command::FocusWorkspace { index: 1 });
                if sent {
                    wm.handle_command(Command::MoveToWorkspace { index: 2 });
                }
                if by_command {
                    wm.handle_command(Command::Minimize);
                }
                alters(&platform, 7, |w| w.minimized = true);
                sends(&mut wm, WindowEventKind::MinimizeStart, 7);
                assert!(!wm.state().is_managed(WindowId(7)));

                desk_changes(&mut wm, &platform, &[main_screen(), portrait_screen()]);
                restores_7_on(&mut wm, &platform, 1);
                let wanted = if sent { (0, 2) } else { (1, 1) };
                let at = wm.state().locate_window(WindowId(7));
                assert_eq!(at, Some(wanted), "by command: {by_command}");
            }
        }
    }

    /// The screen comes back while a redraw has the window down. It was sent
    /// elsewhere and is still there, so its old screen has no claim on it.
    #[test]
    fn a_window_sent_elsewhere_and_down_for_a_redraw_stays_there() {
        let (mut wm, platform) = full_desk();
        desk_changes(&mut wm, &platform, &[main_screen()]);
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        wm.handle_command(Command::MoveToWorkspace { index: 2 });
        wm.start_redraw(vec![Hwnd(7)]);
        sends(&mut wm, WindowEventKind::MinimizeStart, 7);

        desk_changes(&mut wm, &platform, &[main_screen(), portrait_screen()]);
        wm.finish_redraw(wm.next_redraw);
        sends(&mut wm, WindowEventKind::MinimizeEnd, 7);
        assert_eq!(wm.state().locate_window(WindowId(7)), Some((0, 2)));

        alters(&platform, 7, |w| w.minimized = true);
        sends(&mut wm, WindowEventKind::MinimizeStart, 7);
        assert!(!wm.state().is_managed(WindowId(7)));
        restores_7_on(&mut wm, &platform, 1);
        assert_eq!(
            wm.state().locate_window(WindowId(7)),
            Some((0, 2)),
            "it went to the screen it had left"
        );
    }

    #[test]
    fn a_minimized_window_finds_home_when_the_screens_swap_handles() {
        let (mut wm, platform) = full_desk();
        desk_changes(&mut wm, &platform, &[main_screen()]);
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        alters(&platform, 7, |w| w.minimized = true);
        sends(&mut wm, WindowEventKind::MinimizeStart, 7);
        desk_changes(&mut wm, &platform, &[main_screen(), portrait_screen()]);
        let main = MonitorInfo {
            id: MonitorId(2),
            ..main_screen()
        };
        let portrait = MonitorInfo {
            id: MonitorId(1),
            ..portrait_screen()
        };
        desk_changes(&mut wm, &platform, &[main, portrait]);
        restores_7_on(&mut wm, &platform, 2);
        assert_eq!(wm.state().locate_window(WindowId(7)), Some((1, 1)));
    }

    #[test]
    fn a_minimized_window_goes_to_its_own_screen_whichever_returns_first() {
        let stand_in = MonitorInfo {
            device_name: r"\\.\DISPLAY9".into(),
            id: MonitorId(9),
            size: Rect::new(0, 0, 1024, 768),
            work_area: Rect::new(0, 0, 1024, 768),
            ..main_screen()
        };
        for first in [main_screen(), portrait_screen()] {
            let (mut wm, platform) = full_desk();
            desk_changes(&mut wm, &platform, &[main_screen()]);
            desk_changes(&mut wm, &platform, std::slice::from_ref(&stand_in));
            wm.handle_command(Command::FocusWorkspace { index: 1 });
            alters(&platform, 7, |w| w.minimized = true);
            sends(&mut wm, WindowEventKind::MinimizeStart, 7);
            assert!(!wm.state().is_managed(WindowId(7)));
            desk_changes(&mut wm, &platform, &[stand_in.clone(), first]);
            desk_changes(&mut wm, &platform, &[main_screen(), portrait_screen()]);
            restores_7_on(&mut wm, &platform, 1);
            assert_eq!(wm.state().locate_window(WindowId(7)), Some((1, 1)));
        }
    }

    #[test]
    fn the_focus_goes_home_with_its_window() {
        let (mut wm, platform) = full_desk();
        desk_changes(&mut wm, &platform, &[main_screen()]);
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(5));
        desk_changes(&mut wm, &platform, &[main_screen(), portrait_screen()]);
        assert_eq!(wm.state().focused_window_id(), Some(WindowId(5)));
        assert_eq!(wm.state().focused_indices().unwrap(), (1, 0));

        // From a workspace that was not in view when the screen went.
        desk_changes(&mut wm, &platform, &[main_screen()]);
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        assert_eq!(wm.state().focused_window_id(), Some(WindowId(7)));
        desk_changes(&mut wm, &platform, &[main_screen(), portrait_screen()]);
        assert_eq!(wm.state().focused_window_id(), Some(WindowId(7)));
        assert_eq!(wm.state().focused_indices().unwrap(), (1, 1));
    }

    #[test]
    fn a_monocle_and_a_maximized_window_come_back_whole() {
        let (mut wm, platform) = full_desk();
        wm.handle_command(Command::FocusMonitor { index: 1 });
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        wm.handle_command(Command::ToggleMaximize);
        wm.handle_command(Command::FocusWorkspace { index: 0 });
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(5));
        wm.handle_command(Command::ToggleMonocle);
        wm.handle_command(Command::FocusMonitor { index: 0 });

        desk_changes(&mut wm, &platform, &[main_screen()]);
        assert_eq!(wm.state().all_window_ids().count(), 6);
        desk_changes(&mut wm, &platform, &[main_screen(), portrait_screen()]);
        assert_eq!(wm.state().all_window_ids().count(), 6);
        let monocle = wm.state().workspace(1, 0).unwrap().monocle_container();
        let held: Vec<_> = monocle.expect("no monocle").window_ids().collect();
        assert_eq!(held, [WindowId(5)]);

        wm.handle_command(Command::FocusMonitor { index: 1 });
        wm.handle_command(Command::ToggleMonocle);
        wm.handle_command(Command::FocusMonitor { index: 0 });
        assert_desk(&wm);
    }

    #[test]
    fn a_screen_that_goes_or_comes_back_during_a_pause_keeps_its_windows() {
        for back_in_pause in [false, true] {
            let (mut wm, platform) = full_desk();
            wm.handle_command(Command::TogglePause);
            desk_changes(&mut wm, &platform, &[main_screen()]);
            if !back_in_pause {
                wm.handle_command(Command::TogglePause);
            }
            desk_changes(&mut wm, &platform, &[main_screen(), portrait_screen()]);
            if back_in_pause {
                wm.handle_command(Command::TogglePause);
            }
            assert_desk(&wm);
        }
    }

    #[test]
    fn the_screen_gone_longest_is_forgotten_and_its_window_is_not() {
        let (mut wm, platform) = manager_on(vec![window(1, "Editor")], vec![main_screen()]);
        let desk = |n: i32| {
            let size = Rect::new(3840, 0, 4920 + n * 10, 1920);
            MonitorInfo {
                device_description: format!("Model {n}"),
                size,
                work_area: size,
                ..portrait_screen()
            }
        };
        let desks = i32::try_from(lost::MAX_LOST).unwrap() + 1;
        for n in 0..desks {
            desk_changes(&mut wm, &platform, &[main_screen(), desk(n)]);
            let info = window_on_portrait(10 + n as isize, "Opened there");
            platform.windows.lock().unwrap().push(info.clone());
            wm.manage(&info);
            desk_changes(&mut wm, &platform, &[main_screen()]);
        }
        assert_eq!(wm.lost.len(), lost::MAX_LOST);

        desk_changes(&mut wm, &platform, &[main_screen(), desk(0)]);
        assert!(stacks_on(&wm, &desk(0), 0).is_empty());
        desk_changes(&mut wm, &platform, &[main_screen()]);
        desk_changes(&mut wm, &platform, &[main_screen(), desk(desks - 1)]);
        let last = Hwnd(9 + desks as isize);
        assert_eq!(stacks_on(&wm, &desk(desks - 1), 0), [vec![last]]);
        assert_eq!(wm.state().all_window_ids().count(), 1 + desks as usize);
    }

    #[test]
    fn a_returning_screen_leaves_what_the_user_moved_or_closed() {
        let (mut wm, platform) = full_desk();
        desk_changes(&mut wm, &platform, &[main_screen()]);
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(5));
        wm.handle_command(Command::SendToWorkspace { index: 3 });
        platform
            .windows
            .lock()
            .unwrap()
            .retain(|w| w.hwnd != Hwnd(4));
        wm.on_window_event(WindowEventKind::Destroyed, Hwnd(4));
        // Floated by hand here, it stays afloat there.
        floats_by_hand(&mut wm, 3);

        desk_changes(&mut wm, &platform, &[main_screen(), portrait_screen()]);
        assert_eq!(stacks_on(&wm, &main_screen(), 3), [vec![Hwnd(5)]]);
        assert!(stacks_on(&wm, &portrait_screen(), 0).is_empty());
        let mut floats = floats_on(&wm, &portrait_screen());
        floats.sort_unstable();
        assert_eq!(floats, [Hwnd(3), Hwnd(6)]);
        assert!(!wm.state().is_managed(WindowId(4)));
    }

    #[test]
    fn a_returning_screen_leaves_a_new_window_that_got_a_closed_one_s_handle() {
        let (mut wm, platform) = full_desk();
        desk_changes(&mut wm, &platform, &[main_screen()]);
        platform
            .windows
            .lock()
            .unwrap()
            .retain(|w| w.hwnd != Hwnd(4));
        wm.on_window_event(WindowEventKind::Destroyed, Hwnd(4));
        // Windows hands the handle to a new window, which opens on the main screen.
        let stranger = window(4, "Stranger");
        platform.windows.lock().unwrap().push(stranger.clone());
        wm.manage(&stranger);
        let on = |wm: &WindowManager, screen: &MonitorInfo| {
            stacks_on(wm, screen, 0).concat().contains(&Hwnd(4))
        };
        assert!(on(&wm, &main_screen()));

        desk_changes(&mut wm, &platform, &[main_screen(), portrait_screen()]);
        assert!(
            on(&wm, &main_screen()) && !on(&wm, &portrait_screen()),
            "a stranger was taken to the returning screen in a closed window's place"
        );
    }

    #[test]
    fn a_window_minimized_while_its_screen_was_away_goes_back_to_its_workspace() {
        let (mut wm, platform) = full_desk();
        desk_changes(&mut wm, &platform, &[main_screen()]);
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        alters(&platform, 7, |w| w.minimized = true);
        sends(&mut wm, WindowEventKind::MinimizeStart, 7);
        assert!(!wm.state().is_managed(WindowId(7)));
        desk_changes(&mut wm, &platform, &[main_screen(), portrait_screen()]);
        restores_7_on(&mut wm, &platform, 1);
        assert_eq!(wm.state().locate_window(WindowId(7)), Some((1, 1)));
    }

    #[test]
    fn a_returning_screen_has_the_layout_it_had_until_the_file_is_read_again() {
        for reload in [false, true] {
            let (mut wm, platform) = full_desk();
            let entry = r#"{ "workspaces": [ {"name":"1","layout":"BSP"} ] }"#;
            wm.visual_config =
                serde_json::from_str(&format!(r#"{{ "monitors": [ {entry}, {entry} ] }}"#))
                    .unwrap();
            wm.handle_command(Command::FocusMonitor { index: 1 });
            wm.handle_command(Command::ChangeLayout {
                layout: mochi_client::Layout::Columns,
            });
            desk_changes(&mut wm, &platform, &[main_screen()]);
            let wanted = if reload {
                let config = wm.visual_config.clone();
                wm.load_config().expect("a missing file is not an error");
                wm.visual_config = config;
                mochi_core::layout::Layout::Bsp
            } else {
                mochi_core::layout::Layout::Columns
            };
            desk_changes(&mut wm, &platform, &[main_screen(), portrait_screen()]);
            assert_eq!(wm.state().workspace(1, 0).unwrap().layout, wanted);
            assert_eq!(stacks_on(&wm, &portrait_screen(), 0).len(), 2);
        }
    }

    #[test]
    fn a_renegotiation_that_renames_the_displays_leaves_the_workspaces_on_their_panels() {
        let (mut wm, platform) = manager_on(
            vec![window(1, "One"), window(2, "Two")],
            vec![main_screen(), portrait_screen()],
        );
        let moved = wm.state().focused_window_id().expect("nothing is focused");
        wm.handle_command(Command::MoveToMonitor { index: 1 });
        wm.handle_command(Command::FocusMonitor { index: 1 });
        assert!(
            wm.state()
                .workspace(1, 0)
                .unwrap()
                .all_windows()
                .any(|w| w.id == moved),
            "the window never reached the portrait panel"
        );

        // The DisplayPort renegotiation: the same two panels, plugged into the
        // same ports, come back with the GDI name and the handle the other one
        // had. Nothing about either physical screen changed.
        let mut portrait_first = portrait_screen();
        portrait_first.device_name = r"\\.\DISPLAY1".into();
        portrait_first.id = MonitorId(1);
        let mut main_second = main_screen();
        main_second.device_name = r"\\.\DISPLAY2".into();
        main_second.id = MonitorId(2);
        platform.set_monitors(vec![portrait_first, main_second]);
        wm.on_monitor_event(MonitorEventKind::DisplayChange);

        let panel = wm
            .state()
            .monitors()
            .position(|m| m.size == portrait_screen().size)
            .expect("the portrait panel is gone");
        assert!(
            wm.state()
                .workspace(panel, 0)
                .unwrap()
                .all_windows()
                .any(|w| w.id == moved),
            "the workspaces followed the GDI device name onto the other screen"
        );
        assert_eq!(
            wm.state().focused_monitor_idx(),
            panel,
            "the focus followed the name rather than the screen it was on"
        );
    }

    #[test]
    fn a_focused_screen_that_is_rotated_keeps_the_focus() {
        let (mut wm, platform) = manager_on(
            vec![window(1, "One"), window(2, "Two")],
            vec![main_screen(), portrait_screen()],
        );
        wm.handle_command(Command::FocusMonitor { index: 1 });
        assert_eq!(wm.state().focused_monitor_idx(), 1);

        // Same device name and handle, width and height swapped.
        let mut rotated = portrait_screen();
        rotated.size = Rect::new(3840, 0, 5760, 1080);
        rotated.work_area = Rect::new(3840, 0, 5760, 1080);
        platform.set_monitors(vec![main_screen(), rotated.clone()]);
        wm.on_monitor_event(MonitorEventKind::DisplayChange);

        let panel = wm
            .state()
            .monitors()
            .position(|m| m.size == rotated.size)
            .expect("the rotated screen is gone");
        assert_eq!(
            wm.state().focused_monitor_idx(),
            panel,
            "the focus moved off the screen that was only rotated"
        );
    }

    #[test]
    fn an_unchanged_pair_of_screens_keeps_the_focus() {
        let (mut wm, platform) = manager_on(
            vec![window(1, "One"), window(2, "Two")],
            vec![main_screen(), portrait_screen()],
        );
        wm.handle_command(Command::FocusMonitor { index: 1 });

        platform.set_monitors(vec![main_screen(), portrait_screen()]);
        wm.on_monitor_event(MonitorEventKind::DisplayChange);

        assert_eq!(wm.state().focused_monitor_idx(), 1);
    }

    #[test]
    fn an_unplugged_focused_screen_hands_the_focus_to_the_one_left() {
        let (mut wm, platform) = manager_on(
            vec![window(1, "One"), window(2, "Two")],
            vec![main_screen(), portrait_screen()],
        );
        wm.handle_command(Command::FocusMonitor { index: 1 });

        platform.set_monitors(vec![main_screen()]);
        wm.on_monitor_event(MonitorEventKind::DisplayChange);

        assert_eq!(wm.state().monitors().len(), 1);
        assert_eq!(wm.state().focused_monitor_idx(), 0);
        assert_eq!(
            wm.state().focused_monitor().map(|m| m.size).ok(),
            Some(main_screen().size)
        );
    }

    #[test]
    fn an_unplugged_focused_screen_announces_where_the_focus_went() {
        let (mut wm, platform) = manager_on(
            vec![window(1, "One"), window(2, "Two")],
            vec![main_screen(), portrait_screen()],
        );
        wm.handle_command(Command::FocusMonitor { index: 1 });
        assert_eq!(wm.state().focused_window_id(), None);
        wm.sent.lock().unwrap().clear();

        platform.set_monitors(vec![main_screen()]);
        wm.on_monitor_event(MonitorEventKind::DisplayChange);

        let focused = wm
            .state()
            .focused_window_id()
            .expect("a window has the focus");
        let sent = wm.sent.lock().unwrap().clone();
        assert!(
            sent.iter().any(|e| matches!(
                e,
                NotificationEvent::WorkspaceChange {
                    monitor: 0,
                    workspace: 0,
                    ..
                }
            )),
            "{sent:?}"
        );
        assert!(
            sent.iter().any(|e| matches!(
                e,
                NotificationEvent::FocusChange { window: Some(w) } if w.hwnd == focused.get() as i64
            )),
            "{sent:?}"
        );
    }

    #[test]
    fn a_rule_for_a_panel_that_was_asleep_at_startup_routes_once_it_wakes() {
        // The portrait panel is asleep when the configuration is read, so its
        // entry configures nothing and its rule has nowhere to send a window.
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);
        let config = Config::from_json(
            r#"{
                "monitor_index_preferences": {
                    "0": { "left": 3840, "top": 0, "right": 4920, "bottom": 1920 },
                    "1": { "left": 0, "top": 0, "right": 3840, "bottom": 2160 }
                },
                "monitors": [
                    { "workspaces": [ {
                        "name": "1",
                        "layout": "Rows",
                        "workspace_rules": [
                            { "kind": "Title", "id": "Mail", "matching_strategy": "Equals" }
                        ]
                    } ] },
                    { "workspaces": [ { "name": "1", "layout": "BSP" } ] }
                ]
            }"#,
        )
        .expect("the configuration parses");
        config.apply_to(&mut wm.core);
        wm.visual_config = config.clone();
        wm.workspace_rules = WindowManager::routing(&config, &wm.core);
        assert!(wm.workspace_rules.is_empty());

        platform.set_monitors(vec![main_screen(), portrait_screen()]);
        wm.on_monitor_event(MonitorEventKind::DisplayChange);
        let panel = wm
            .state()
            .monitors()
            .position(|m| m.size == portrait_screen().size)
            .expect("the portrait panel never arrived");
        assert_eq!(
            wm.state().workspace(panel, 0).unwrap().layout,
            mochi_core::Layout::Rows
        );

        platform.windows.lock().unwrap().push(window(2, "Mail"));
        wm.on_window_event(WindowEventKind::Created, Hwnd(2));
        assert_eq!(
            wm.state().locate_window(WindowId(2)),
            Some((panel, 0)),
            "the rule stayed asleep with the panel"
        );
    }

    #[test]
    fn a_reload_keeps_the_visuals_a_command_turned_on() {
        let (mut wm, _) = manager(vec![window(1, "One")]);
        wm.handle_command(Command::ToggleTransparency);
        wm.handle_command(Command::AnimationDuration { duration: 80 });
        assert!(wm.session.settings.transparency);

        // The configuration file at this path does not exist, so it carries no
        // visual key at all: everything the two commands set has to survive it.
        wm.load_config().expect("a missing file is not an error");

        assert!(
            wm.session.settings.transparency,
            "`mochic state` stopped reporting it"
        );
        assert_eq!(
            wm.visual_config.transparency,
            Some(true),
            "the managers were rebuilt without the transparency that is on"
        );
        assert_eq!(wm.session.settings.animation_duration, 80);
        assert_eq!(
            wm.visual_config.animation.unwrap_or_default().duration,
            Some(80),
            "the animator was rebuilt with the default duration"
        );

        // The next toggle has to turn it off rather than be swallowed by a
        // stale reading of a setting the reload had already switched off.
        wm.handle_command(Command::ToggleTransparency);
        assert!(!wm.session.settings.transparency);
        assert_eq!(wm.visual_config.transparency, Some(false));
    }

    #[test]
    fn a_change_layout_to_the_layout_it_already_had_announces_nothing() {
        let (mut wm, _) = manager(vec![window(1, "One")]);
        wm.handle_command(Command::ChangeLayout {
            layout: mochi_client::Layout::Rows,
        });
        assert_eq!(
            wm.layout_changes().len(),
            1,
            "a real layout change has to go out"
        );

        wm.handle_command(Command::ChangeLayout {
            layout: mochi_client::Layout::Rows,
        });
        assert_eq!(
            wm.layout_changes().len(),
            1,
            "a layout that did not change was announced to every subscriber"
        );
    }

    #[test]
    fn a_window_that_brings_a_layout_rule_into_play_announces_the_layout() {
        let (mut wm, platform) = manager(vec![window(1, "One")]);
        wm.core
            .workspace_mut(0, 0)
            .unwrap()
            .layout_rules
            .insert(2, mochi_core::layout::Layout::Columns);

        platform.windows.lock().unwrap().push(window(2, "Two"));
        wm.on_window_event(WindowEventKind::Created, Hwnd(2));
        assert_eq!(wm.layout_changes(), ["Columns"], "the state says Columns");

        platform
            .windows
            .lock()
            .unwrap()
            .retain(|w| w.hwnd != Hwnd(2));
        wm.on_window_event(WindowEventKind::Destroyed, Hwnd(2));
        assert_eq!(wm.layout_changes(), ["Columns", "BSP"], "and BSP again");
    }

    #[test]
    fn a_float_rule_for_a_tiled_window_announces_the_layout() {
        let (mut wm, _) = manager(vec![window(1, "One"), window(2, "Two")]);
        wm.core
            .workspace_mut(0, 0)
            .unwrap()
            .layout_rules
            .insert(2, mochi_core::layout::Layout::Columns);

        wm.handle_command(Command::FloatRule {
            identifier: mochi_client::RuleIdentifier::Title,
            id: "Two".into(),
            matching_strategy: mochi_client::MatchingStrategy::Equals,
        });
        assert!(wm.is_floating(WindowId(2)));
        assert_eq!(wm.layout_changes(), ["BSP"], "one tile left, so BSP again");
    }

    #[test]
    fn a_title_a_float_rule_starts_to_match_announces_the_layout() {
        let (mut wm, platform) = manager(vec![window(1, "One"), window(2, "Two")]);
        wm.core
            .workspace_mut(0, 0)
            .unwrap()
            .layout_rules
            .insert(2, mochi_core::layout::Layout::Columns);
        wm.handle_command(Command::FloatRule {
            identifier: mochi_client::RuleIdentifier::Title,
            id: "Later".into(),
            matching_strategy: mochi_client::MatchingStrategy::Equals,
        });
        assert!(wm.layout_changes().is_empty());

        for w in platform.windows.lock().unwrap().iter_mut() {
            if w.hwnd == Hwnd(2) {
                w.title = "Later".into();
            }
        }
        wm.on_window_event(WindowEventKind::NameChange, Hwnd(2));
        assert!(wm.is_floating(WindowId(2)));
        assert_eq!(wm.layout_changes(), ["BSP"], "one tile left, so BSP again");
    }

    #[test]
    fn a_reload_that_changes_the_layout_announces_it() {
        let dir = std::env::temp_dir().join(format!("mochi-layout-reload-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let config = dir.join("mochi.json");
        std::fs::write(&config, "{}").expect("write");
        let platform = Arc::new(FakePlatform::new(vec![window(1, "One")]));
        let (tx, rx) = std::sync::mpsc::channel();
        let session = crate::state::State::new(config.clone(), true);
        let mut wm = WindowManager::new(platform, tx, rx, session).expect("a manager");

        std::fs::write(
            &config,
            r#"{ "monitors": [ { "workspaces": [ { "layout": "Rows" } ] } ] }"#,
        )
        .expect("rewrite");
        wm.reload_config().expect("the file parses");
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(
            wm.state().workspace(0, 0).unwrap().effective_layout(),
            mochi_core::layout::Layout::Rows
        );
        assert_eq!(wm.layout_changes(), ["Rows"]);
    }

    #[test]
    fn a_visual_command_lands_in_the_configuration_the_managers_read() {
        let (mut wm, _) = manager(vec![window(1, "One")]);
        for command in [
            Command::BorderWidth { width: 12 },
            Command::BorderOffset { offset: -3 },
            Command::BorderStyle {
                style: mochi_client::BorderStyle::Rounded,
            },
            Command::BorderColour {
                kind: mochi_client::WindowKind::Single,
                r: 255,
                g: 187,
                b: 223,
            },
        ] {
            assert_eq!(wm.handle_command(command).0, Response::Ok);
        }

        assert_eq!(wm.visual_config.border_width, Some(12));
        assert_eq!(wm.visual_config.border_offset, Some(-3));
        assert_eq!(
            wm.visual_config.border_style,
            Some(mochi_core::config::BorderStyle::Rounded)
        );
        assert_eq!(
            wm.visual_config.border_colours.and_then(|c| c.single),
            Some(Colour::new(255, 187, 223)),
            "a colour used to be logged and thrown away"
        );
    }

    #[test]
    fn mochic_state_reports_a_visual_change_without_a_reload() {
        let (mut wm, _) = manager(vec![window(1, "One")]);
        wm.handle_command(Command::BorderWidth { width: 9 });
        wm.handle_command(Command::BorderColour {
            kind: mochi_client::WindowKind::Unfocused,
            r: 49,
            g: 50,
            b: 68,
        });
        wm.handle_command(Command::AnimationStyle {
            style: mochi_client::AnimationStyle::EaseOutQuad,
        });

        let settings = &wm.session().settings;
        assert_eq!(settings.border_width, 9);
        assert_eq!(
            settings.border_colours.unfocused,
            Some(Colour::new(49, 50, 68))
        );
        assert_eq!(
            settings.animation_style,
            mochi_client::AnimationStyle::EaseOutQuad
        );
    }

    #[test]
    fn turning_animation_on_starts_the_animator_with_the_settings_given() {
        let (mut wm, _) = manager(vec![window(1, "One")]);
        assert!(!wm.visuals.is_animating());

        wm.handle_command(Command::AnimationDuration { duration: 80 });
        wm.handle_command(Command::AnimationFps { fps: 30 });
        wm.handle_command(Command::Animation {
            state: BooleanState::Enable,
        });

        assert!(
            wm.visuals.is_animating(),
            "the animator runs as soon as the command lands, not after a reload"
        );
        assert_eq!(wm.visuals.animation().duration, Some(80));
        assert_eq!(wm.visuals.animation().fps, Some(30));

        wm.handle_command(Command::Animation {
            state: BooleanState::Disable,
        });
        assert!(!wm.visuals.is_animating());
    }

    #[test]
    fn toggling_transparency_twice_ends_where_it_started() {
        let (mut wm, _) = manager(vec![window(1, "One")]);
        wm.handle_command(Command::ToggleTransparency);
        assert!(wm.session().settings.transparency);
        assert_eq!(wm.visual_config.transparency, Some(true));

        wm.handle_command(Command::ToggleTransparency);
        assert!(!wm.session().settings.transparency);
        assert_eq!(wm.visual_config.transparency, Some(false));
    }

    #[test]
    fn a_workspace_switch_that_minimizes_keeps_owing_every_window_back() {
        // With `window_hiding_behaviour: minimize` Mochi's own minimize comes
        // back as a MinimizeStart event, exactly the way its cloak comes back
        // as a Cloaked event. Acting on it unmanages the whole workspace that
        // was just hidden, and `unmanage` clears the hidden record too, so
        // nothing is left that knows those windows are off screen.
        let (mut wm, platform) = manager(vec![window(1, "One"), window(2, "Two")]);
        wm.core.window_hiding_behaviour = HidingBehaviour::Minimize;
        wm.handle_command(Command::FocusWorkspace { index: 1 });

        wm.on_window_event(WindowEventKind::MinimizeStart, Hwnd(1));
        wm.on_window_event(WindowEventKind::MinimizeStart, Hwnd(2));
        assert_eq!(
            wm.state().all_window_ids().count(),
            2,
            "a workspace switch unmanaged the windows it had just hidden"
        );
        assert_eq!(
            wm.hidden().lock().unwrap().len(),
            2,
            "mochi forgot it owes these windows back, so nothing will restore them"
        );

        platform.shows.lock().unwrap().clear();
        wm.handle_command(Command::FocusWorkspace { index: 0 });
        let restored: Vec<_> = platform
            .shows
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, state)| *state == ShowState::Restore)
            .map(|(hwnd, _)| *hwnd)
            .collect();
        assert!(
            restored.contains(&Hwnd(1)) && restored.contains(&Hwnd(2)),
            "the windows stayed minimized on the way back: {restored:?}"
        );
    }

    #[test]
    fn a_destroyed_window_stops_being_the_foreground() {
        // Windows hands the handle of a dead window to the next one, and
        // `focus_hwnd` refuses a handle it believes already has the focus.
        let (mut wm, platform) = manager(vec![window(1, "One")]);
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
        assert_eq!(wm.foreground, Some(Hwnd(1)));

        wm.on_window_event(WindowEventKind::Destroyed, Hwnd(1));
        assert_eq!(
            wm.foreground, None,
            "a destroyed handle was left as the foreground"
        );

        platform.focused.lock().unwrap().clear();
        wm.focus_hwnd(Hwnd(1));
        assert_eq!(
            platform.focused.lock().unwrap().as_slice(),
            [Hwnd(1)],
            "a new window on the recycled handle was never focused"
        );
    }

    #[test]
    fn a_window_that_only_went_off_screen_keeps_its_place_in_the_routing_ledger() {
        // `initial_workspace_rules` apply the first time a window is seen. A
        // user minimize, a virtual desktop cloak and a rule change all reach
        // `unmanage` with the window still alive, and forgetting the routing
        // there teleports the window back to its initial workspace.
        let (mut wm, _) = manager(vec![window(1, "One")]);
        assert!(wm.routed.contains(&Hwnd(1)));

        wm.on_window_event(WindowEventKind::MinimizeStart, Hwnd(1));
        assert!(
            wm.routed.contains(&Hwnd(1)),
            "a minimized window would be routed by the initial rules all over again"
        );

        wm.on_window_event(WindowEventKind::MinimizeEnd, Hwnd(1));
        wm.on_window_event(WindowEventKind::Destroyed, Hwnd(1));
        assert!(
            !wm.routed.contains(&Hwnd(1)),
            "a dead handle stayed in the ledger, so the window that inherits it \
             is treated as one that has already been routed"
        );
    }

    #[test]
    fn an_initial_workspace_rule_does_not_fire_again_after_a_minimize() {
        let (mut wm, _) = manager(vec![window(1, "One")]);
        wm.workspace_rules.push(WorkspaceRule {
            monitor: 0,
            workspace: 0,
            rule: MatchingRule::simple(
                ApplicationIdentifier::Title,
                "One".to_owned(),
                MatchingStrategy::Equals,
            ),
            initial_only: true,
        });
        // The user moves it somewhere else.
        wm.handle_command(Command::MoveToWorkspace { index: 1 });
        assert_eq!(wm.state().locate_window(WindowId(1)), Some((0, 1)));

        wm.on_window_event(WindowEventKind::MinimizeStart, Hwnd(1));
        wm.on_window_event(WindowEventKind::MinimizeEnd, Hwnd(1));
        assert_eq!(
            wm.state().locate_window(WindowId(1)),
            Some((0, 1)),
            "the window teleported back to its initial workspace on a restore"
        );
    }

    /// Whether Mochi restored, focused or placed `hwnd` since the platform's
    /// records were last read.
    fn touched(platform: &FakePlatform, hwnd: Hwnd) -> bool {
        platform
            .shows
            .lock()
            .unwrap()
            .iter()
            .any(|&(shown, state)| shown == hwnd && state != ShowState::Minimize)
            || platform.focused.lock().unwrap().contains(&hwnd)
            || platform
                .history
                .lock()
                .unwrap()
                .iter()
                .any(|&(moved, _)| moved == hwnd)
    }

    fn forget_touches(platform: &FakePlatform) {
        platform.shows.lock().unwrap().clear();
        platform.focused.lock().unwrap().clear();
        platform.clear_history();
    }

    #[test]
    fn a_minimized_window_stays_minimized_when_its_title_changes() {
        // A music player renames its window at every song. The user had it
        // minimized under a fullscreen game, and each rename took it back
        // into the layout, which restored it and raised it over the game.
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Game"), window(2, "Song one")], Hwnd(1));
        platform.windows.lock().unwrap()[1].minimized = true;
        wm.on_window_event(WindowEventKind::MinimizeStart, Hwnd(2));
        assert!(!wm.core.is_managed(WindowId(2)));
        forget_touches(&platform);

        platform.windows.lock().unwrap()[1].title = "Song two".into();
        wm.on_window_event(WindowEventKind::NameChange, Hwnd(2));
        assert!(
            !wm.core.is_managed(WindowId(2)),
            "a rename took a minimized window back into the layout"
        );
        assert!(
            !touched(&platform, Hwnd(2)),
            "a rename restored, focused or moved a window the user minimized"
        );

        // Some applications hand their minimized window the foreground
        // without restoring it; that is not the user bringing it back either.
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(2));
        assert!(!wm.core.is_managed(WindowId(2)));
        assert!(!touched(&platform, Hwnd(2)));
    }

    #[test]
    fn a_window_minimized_before_the_start_is_left_on_the_taskbar() {
        let mut minimized = window(2, "Terminal");
        minimized.minimized = true;
        let (wm, platform) = manager(vec![window(1, "Editor"), minimized]);
        assert!(
            !wm.core.is_managed(WindowId(2)),
            "the start took over a window the user had minimized"
        );
        assert!(!touched(&platform, Hwnd(2)));
    }

    #[test]
    fn a_manage_rule_added_at_runtime_leaves_a_minimized_window_on_the_taskbar() {
        // Two windows of one tool the heuristics skip; the user has put one
        // of them away before the rule that describes both arrives.
        let palette = |id, title| {
            let mut w = window(id, title);
            w.exe = "Palette.exe".into();
            w.ex_style = crate::platform::types::ex_style::WS_EX_TOOLWINDOW;
            w
        };
        let mut put_away = palette(3, "Colours");
        put_away.minimized = true;
        let (mut wm, platform) =
            manager(vec![window(1, "Editor"), put_away, palette(4, "Brushes")]);
        assert_eq!(wm.state().all_window_ids().count(), 1, "skipped at startup");

        let (response, _) = wm.handle_command(Command::ManageRule {
            identifier: mochi_client::RuleIdentifier::Exe,
            id: "Palette.exe".into(),
            matching_strategy: mochi_client::MatchingStrategy::Equals,
        });
        assert_eq!(response, Response::Ok);

        assert!(
            wm.core.is_managed(WindowId(4)),
            "the rule did not adopt the window it describes"
        );
        assert!(
            !wm.core.is_managed(WindowId(3)),
            "the rule pulled a window the user had minimized into a tile"
        );
        assert!(!touched(&platform, Hwnd(3)));
    }

    #[test]
    fn a_window_minimized_during_a_pause_is_left_on_the_taskbar_when_it_ends() {
        let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Terminal")]);
        wm.handle_command(Command::TogglePause);
        assert!(wm.state().is_paused);

        // While Mochi is paused the user puts one window away and opens another.
        platform.windows.lock().unwrap()[1].minimized = true;
        wm.on_window_event(WindowEventKind::MinimizeStart, Hwnd(2));
        platform
            .windows
            .lock()
            .unwrap()
            .push(window(3, "Opened while paused"));
        wm.on_window_event(WindowEventKind::Created, Hwnd(3));
        assert!(
            !wm.core.is_managed(WindowId(2)),
            "a window minimized during the pause should have left the model"
        );
        forget_touches(&platform);

        wm.handle_command(Command::TogglePause);

        assert!(
            wm.core.is_managed(WindowId(3)),
            "the window opened during the pause was never picked up"
        );
        assert!(
            !wm.core.is_managed(WindowId(2)),
            "the end of the pause pulled a window the user had minimized into a tile"
        );
        assert!(!touched(&platform, Hwnd(2)));
    }

    #[test]
    fn a_restored_window_is_taken_back_even_while_it_still_reads_minimized() {
        // The restore's own event is the user bringing the window back. It
        // can be read before Windows has finished the restore, so the window
        // may still answer that it is minimized.
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Game"), window(2, "Song one")], Hwnd(1));
        platform.windows.lock().unwrap()[1].minimized = true;
        wm.on_window_event(WindowEventKind::MinimizeStart, Hwnd(2));

        wm.on_window_event(WindowEventKind::MinimizeEnd, Hwnd(2));
        assert!(
            wm.core.is_managed(WindowId(2)),
            "the user restored a window and it was never tiled again"
        );
    }

    /// A rule that matches one window by its exact title.
    fn titled(title: &str) -> MatchingRule {
        MatchingRule::simple(
            ApplicationIdentifier::Title,
            title.to_owned(),
            MatchingStrategy::Equals,
        )
    }

    #[test]
    fn an_application_that_closes_to_the_tray_keeps_its_place_in_the_ledgers() {
        // An application in `tray_and_multi_window_applications` does not die
        // when its window goes away: the handle is still a window and the same
        // one comes back out of the tray. Treated as an ordinary destroy it
        // leaves the routing ledger, and `initial_workspace_rules` then route
        // it a second time, onto a workspace the user had moved it off.
        let (mut wm, _) = manager(vec![window(1, "Tray")]);
        wm.core
            .rules
            .tray_and_multi_window_applications
            .push(titled("Tray"));
        wm.workspace_rules.push(WorkspaceRule {
            monitor: 0,
            workspace: 0,
            rule: titled("Tray"),
            initial_only: true,
        });
        wm.handle_command(Command::MoveToWorkspace { index: 1 });
        assert_eq!(wm.state().locate_window(WindowId(1)), Some((0, 1)));

        // Closed to the tray: the window is gone from the screen, the handle
        // is not gone from the desktop.
        wm.on_window_event(WindowEventKind::Destroyed, Hwnd(1));
        assert_eq!(
            wm.state().all_window_ids().count(),
            0,
            "a window that is not on screen has no business in the layout"
        );
        assert!(
            wm.routed.contains(&Hwnd(1)),
            "the window was forgotten while it sat in the tray"
        );

        // Opened again from the tray.
        wm.on_window_event(WindowEventKind::Shown, Hwnd(1));
        assert_eq!(
            wm.state().locate_window(WindowId(1)),
            Some((0, 1)),
            "the window came back on its initial workspace instead of the one \
             the user had left it on"
        );
    }

    #[test]
    fn a_window_that_really_is_gone_still_leaves_the_ledger() {
        // The other half of the same rule: quitting a tray application for
        // good destroys its window like anything else, and the handle Windows
        // hands out next must be routed on its own account.
        let (mut wm, platform) = manager(vec![window(1, "Tray")]);
        wm.core
            .rules
            .tray_and_multi_window_applications
            .push(titled("Tray"));
        platform.windows.lock().unwrap().clear();

        wm.on_window_event(WindowEventKind::Destroyed, Hwnd(1));
        assert!(
            !wm.routed.contains(&Hwnd(1)),
            "a dead handle stayed in the ledger because the application once \
             had a tray icon"
        );
    }

    #[test]
    fn a_reused_window_is_routed_again_when_its_contents_change() {
        // An application in `object_name_change_applications` opens a document
        // in the window it already has. Nothing is created, so the workspace
        // routing is never asked, and the rule the user wrote for that
        // document never applies.
        let (mut wm, platform) = manager(vec![window(1, "Inbox")]);
        // The workspace the rule points at, the way a configuration file with
        // a `workspace_rules` entry in it would have made it.
        wm.core
            .monitors_mut()
            .get_mut(0)
            .unwrap()
            .ensure_workspaces(2);
        wm.core
            .rules
            .object_name_change_applications
            .push(MatchingRule::simple(
                ApplicationIdentifier::Exe,
                "Editor.exe".to_owned(),
                MatchingStrategy::Equals,
            ));
        wm.workspace_rules.push(WorkspaceRule {
            monitor: 0,
            workspace: 1,
            rule: titled("Report"),
            initial_only: false,
        });
        assert_eq!(wm.state().locate_window(WindowId(1)), Some((0, 0)));

        platform.windows.lock().unwrap()[0].title = "Report".into();
        wm.on_window_event(WindowEventKind::NameChange, Hwnd(1));
        assert_eq!(
            wm.state().locate_window(WindowId(1)),
            Some((0, 1)),
            "the new contents never reached the workspace rule written for them"
        );
        assert_eq!(wm.state().window(WindowId(1)).unwrap().title, "Report");
        assert!(
            wm.hidden().lock().unwrap().contains(Hwnd(1)),
            "the window was moved to a workspace nobody is looking at and left \
             on screen, and nothing knows it is owed back"
        );
    }

    #[test]
    fn a_maximized_or_monocled_window_keeps_its_title_up_to_date() {
        for command in [Command::ToggleMaximize, Command::ToggleMonocle] {
            let (mut wm, platform) = manager(vec![window(1, "Inbox"), window(2, "Editor")]);
            wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
            wm.handle_command(command.clone());
            platform.windows.lock().unwrap()[0].title = "Report".into();
            wm.on_window_event(WindowEventKind::NameChange, Hwnd(1));
            assert_eq!(
                wm.state().window(WindowId(1)).unwrap().title,
                "Report",
                "{command:?}"
            );
        }
    }

    #[test]
    fn a_window_that_was_not_named_a_reuser_is_left_where_it_is() {
        // The same rename without the rule. A title change is an everyday
        // event and must not move anybody's window on its own.
        let (mut wm, platform) = manager(vec![window(1, "Inbox")]);
        wm.core
            .monitors_mut()
            .get_mut(0)
            .unwrap()
            .ensure_workspaces(2);
        wm.workspace_rules.push(WorkspaceRule {
            monitor: 0,
            workspace: 1,
            rule: titled("Report"),
            initial_only: false,
        });

        platform.windows.lock().unwrap()[0].title = "Report".into();
        wm.on_window_event(WindowEventKind::NameChange, Hwnd(1));
        assert_eq!(
            wm.state().locate_window(WindowId(1)),
            Some((0, 0)),
            "a plain title change moved a window to another workspace"
        );
    }

    #[test]
    fn a_slow_application_is_given_a_second_layout_pass() {
        // A window in `slow_application_identifiers` is not ready to be placed
        // at the moment it appears, so the first placement is the one it
        // resizes itself out of. The loop owns the state and cannot wait for
        // it; the second pass has to come back through the channel.
        let (mut wm, platform) = manager(vec![window(1, "One")]);
        wm.core
            .rules
            .slow_application_identifiers
            .push(titled("Slow"));

        platform.windows.lock().unwrap().push(window(2, "Slow"));
        wm.on_window_event(WindowEventKind::Created, Hwnd(2));
        assert_eq!(wm.state().all_window_ids().count(), 2);

        let deferred = wm
            .rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("a slow application was tiled once and never again");
        platform.clear_history();
        wm.on_event(deferred);
        assert_eq!(
            platform.rect_of(Hwnd(2)),
            wm.state().rect_for_window(WindowId(2)),
            "the deferred pass did not put the slow window in its tile"
        );
    }

    #[test]
    fn an_ordinary_application_is_not_tiled_twice() {
        let (wm, _) = manager(vec![window(1, "One")]);
        assert!(
            wm.rx
                .recv_timeout(std::time::Duration::from_millis(50))
                .is_err(),
            "every window is now paying for the slow ones"
        );
    }

    #[test]
    fn a_floating_windows_border_follows_the_frame_the_user_sees() {
        // `GetWindowRect` includes the invisible resize border, so a border
        // drawn around it sits several pixels off on every edge.
        let mut floating = window(1, "Floating");
        floating.rect = Rect::new(0, 0, 800, 600);
        floating.frame = Rect::new(7, 0, 793, 593);
        let (mut wm, _) = manager(vec![floating, window(2, "Tiled")]);
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
        wm.handle_command(Command::ToggleFloat);

        let targets = wm.visuals_targets();
        let (_, rect, _) = targets
            .tiled
            .iter()
            .find(|(hwnd, _, _)| *hwnd == Hwnd(1))
            .expect("the floating window got no border at all");
        assert_eq!(
            *rect,
            Rect::new(7, 0, 793, 593),
            "the border was drawn around the window rect, not the visible frame"
        );
    }

    #[test]
    fn a_window_that_cannot_be_layered_is_never_faded() {
        // Browser engine windows, and anything else presenting through
        // DirectComposition, turn grey once layered. They keep their border
        // and full opacity with no rule naming them; an ordinary window beside
        // them still fades.
        let plain = WindowInfo {
            class: "Notepad".into(),
            exe: "notepad.exe".into(),
            ..window(2, "Plain")
        };
        let composited = WindowInfo {
            class: "CASCADIA_HOSTING_WINDOW_CLASS".into(),
            exe: "WindowsTerminal.exe".into(),
            ex_style: mochi_core::layering::WS_EX_NOREDIRECTIONBITMAP,
            ..window(3, "Composited")
        };
        let (mut wm, _) = manager(vec![
            window(1, "Engine app"),
            plain,
            composited,
            window(4, "Focused"),
        ]);
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(4));

        let targets = wm.visuals_targets();
        assert_eq!(targets.focused, Some(Hwnd(4)));
        assert_eq!(
            targets.unfocused,
            vec![Hwnd(2)],
            "only the ordinary window may be faded"
        );
        assert_eq!(targets.tiled.len(), 4, "every window keeps its border");
    }

    /// A window that Windows reports on the second screen.
    fn window_on_portrait(hwnd: isize, title: &str) -> WindowInfo {
        WindowInfo {
            monitor: Some(MonitorId(2)),
            rect: Rect::new(3840, 0, 4920, 1920),
            frame: Rect::new(3840, 0, 4920, 1920),
            ..window(hwnd, title)
        }
    }

    #[test]
    fn every_monitor_gets_a_border_in_the_same_pass() {
        // `BorderManager::update` is handed the complete desired set and
        // removes every border it was not shown, so one monitor's targets on
        // their own delete the borders of all the others.
        let (wm, _) = manager_on(
            vec![window(1, "Main"), window_on_portrait(2, "Portrait")],
            vec![main_screen(), portrait_screen()],
        );
        assert_eq!(wm.state().monitors().len(), 2);
        assert_eq!(wm.state().locate_window(WindowId(2)), Some((1, 0)));

        let targets = wm.visuals_targets();
        let drawn: Vec<Hwnd> = targets.tiled.iter().map(|(hwnd, _, _)| *hwnd).collect();
        assert!(
            drawn.contains(&Hwnd(1)) && drawn.contains(&Hwnd(2)),
            "one monitor's pass left the other monitor's window out, so its \
             border is removed on every retile: {drawn:?}"
        );
        assert_eq!(
            targets.focused.iter().count(),
            1,
            "only the window the desktop focus is on may carry the focused border"
        );
    }

    #[test]
    fn a_maximized_workspace_only_drops_the_borders_of_its_own_monitor() {
        let (mut wm, _) = manager_on(
            vec![window(1, "Main"), window_on_portrait(2, "Portrait")],
            vec![main_screen(), portrait_screen()],
        );
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
        wm.handle_command(Command::ToggleMaximize);
        assert!(wm.state().workspace(0, 0).unwrap().is_maximized());

        let targets = wm.visuals_targets();
        let drawn: Vec<Hwnd> = targets.tiled.iter().map(|(hwnd, _, _)| *hwnd).collect();
        assert_eq!(
            drawn,
            vec![Hwnd(2)],
            "maximizing on one screen took the borders off every other screen"
        );
    }

    #[test]
    fn a_window_is_named_in_the_record_before_it_goes_off_screen() {
        // A cloaked, hidden or minimized window is exactly the sort
        // `window_info` fails on, and an entry with pid 0 and no class can
        // never be told apart from a handle Windows has since reused.
        let subject = WindowInfo {
            pid: 4242,
            ..window(1, "One")
        };
        let (mut wm, platform) = manager(vec![subject]);
        platform.vanish_when_hidden(Hwnd(1));

        wm.handle_command(Command::FocusWorkspace { index: 1 });
        let hidden = wm.hidden();
        let hidden = hidden.lock().unwrap();
        assert_eq!(
            hidden.identity.get(&Hwnd(1)),
            Some(&(4242, "Chrome_WidgetWin_1".to_owned())),
            "the identity was read after the window was hidden, so the record \
             carries a name that can never match"
        );
    }

    #[test]
    fn a_paused_daemon_refuses_the_commands_it_would_not_carry_out() {
        let (mut wm, platform) = manager(vec![window(1, "One"), window(2, "Two")]);
        wm.handle_command(Command::TogglePause);
        assert!(wm.state().is_paused);

        platform.clear_history();
        for command in [Command::Close, Command::Promote, Command::Retile] {
            let name = command.name();
            let (response, _) = wm.handle_command(command);
            assert_eq!(
                response.error_message(),
                Some(PAUSED),
                "{name} answered Ok while paused, having changed nothing"
            );
        }
        assert!(platform.rect_of(Hwnd(1)).is_none());

        // The command that lifts the pause still has to work.
        let (response, _) = wm.handle_command(Command::TogglePause);
        assert!(response.is_ok());
        assert!(!wm.state().is_paused);
    }

    #[test]
    fn a_reload_of_a_file_that_did_not_parse_is_not_an_ok() {
        let (mut wm, _) = manager(vec![window(1, "One")]);
        let broken = std::env::temp_dir().join("mochi-wm-broken-config.json");
        std::fs::write(&broken, b"{ this is not json").unwrap();
        wm.session.config_path = broken.clone();

        let (response, _) = wm.handle_command(Command::ReloadConfiguration);
        assert!(
            response.error_message().is_some(),
            "mochic reload-configuration reported success for a file nothing \
             could be read from"
        );
        let _ = std::fs::remove_file(&broken);
    }

    #[test]
    fn a_reload_of_a_hotkey_file_mochi_cannot_read_is_not_an_ok() {
        let (mut wm, _) = manager(vec![window(1, "One")]);
        let keys = std::env::temp_dir().join("mochi-wm-utf16-hotkeys");
        // What Notepad saves as "Unicode": UTF-16 LE with a byte order mark.
        let text = "alt + h : focus left\n";
        let utf16: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain(text.encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        std::fs::write(&keys, utf16).unwrap();
        wm.hotkey_path = Some(keys.clone());

        for _ in 0..2 {
            let (response, _) = wm.handle_command(Command::ReloadConfiguration);
            let message = response.error_message().unwrap_or_default().to_owned();
            assert!(
                message.ends_with("binds no keys from it: save it as UTF-8."),
                "mochic reload-configuration reported success for a hotkey file no key \
                 could be read from: {message:?}"
            );
            assert_eq!(wm.hotkey_document()["errors"][0], message.as_str());
        }

        // A file with one bad line is still used, so the reload stays an Ok.
        std::fs::write(&keys, "alt + h : focus left\nalt + nosuchkey : retile\n").unwrap();
        let (response, _) = wm.handle_command(Command::ReloadConfiguration);
        assert!(response.is_ok(), "{:?}", response.error_message());
        let _ = std::fs::remove_file(&keys);
    }

    #[test]
    fn a_refused_reload_says_where_the_file_is_broken() {
        let (mut wm, _) = manager(vec![window(1, "One")]);
        let broken = std::env::temp_dir().join("mochi-wm-open-string-config.json");
        std::fs::write(&broken, "{\n  \"border_style\": \"Rounded\n}\n").unwrap();
        wm.session.config_path = broken.clone();

        let (response, _) = wm.handle_command(Command::ReloadConfiguration);
        let message = response.error_message().unwrap_or_default().to_owned();
        let _ = std::fs::remove_file(&broken);
        assert!(
            message.contains("a string is not closed on its line"),
            "{message}"
        );
        assert!(message.ends_with(" at line 2 column 27"), "{message}");
    }

    /// A manager on a `mochi.json` whose `apps.json` beside it ignores `madeup.exe`.
    fn manager_with_rule_file(name: &str) -> (WindowManager, Arc<FakePlatform>, PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("mochi-wm-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let apps = dir.join("apps.json");
        std::fs::write(&apps, RULE_FILE).unwrap();
        let config = dir.join("mochi.json");
        write_config_naming(&config, &apps, 10);
        let platform = Arc::new(FakePlatform::new(vec![window(1, "Editor")]));
        let (tx, rx) = std::sync::mpsc::channel();
        let session = State::new(config.clone(), true);
        let wm = WindowManager::new(Arc::clone(&platform) as Arc<dyn Platform>, tx, rx, session)
            .unwrap();
        (wm, platform, config, apps)
    }

    const RULE_FILE: &str =
        r#"{ "Made Up": { "ignore": [{ "kind": "Exe", "id": "madeup.exe" }] } }"#;

    fn write_config_naming(config: &Path, apps: &Path, padding: i32) {
        let apps = apps.display().to_string().replace('\\', "\\\\");
        std::fs::write(
            config,
            format!(
                r#"{{ "app_specific_configuration_path": "{apps}", "default_workspace_padding": {padding} }}"#
            ),
        )
        .unwrap();
    }

    /// Whether a `madeup.exe` window that opens now is tiled.
    fn madeup_is_tiled(wm: &mut WindowManager, platform: &FakePlatform, hwnd: isize) -> bool {
        let mut made_up = window(hwnd, "Made Up");
        made_up.exe = "madeup.exe".into();
        platform.windows.lock().unwrap().push(made_up);
        wm.on_window_event(WindowEventKind::Created, Hwnd(hwnd));
        wm.state().is_managed(window_id(Hwnd(hwnd)))
    }

    fn app_rule_findings(wm: &WindowManager) -> Vec<String> {
        let Response::Doctor { doctor } = wm.diagnose() else {
            panic!("doctor answered with the wrong kind of response");
        };
        doctor["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["kind"] == "app-rules")
            .map(|f| {
                assert_eq!(f["hwnd"], "", "{f}");
                f["detail"].as_str().unwrap().to_owned()
            })
            .collect()
    }

    #[test]
    fn a_reload_that_cannot_read_the_rule_file_keeps_its_rules_and_is_not_an_ok() {
        let (mut wm, platform, config, apps) = manager_with_rule_file("rule-file-reload");
        let shown = apps.display().to_string();
        assert_eq!(wm.state().rules.ignore_rules.len(), 1);
        assert!(app_rule_findings(&wm).is_empty());

        let half_written = &RULE_FILE[..RULE_FILE.len() / 2];
        let breakages: [(&str, &dyn Fn()); 3] = [
            ("missing", &|| std::fs::remove_file(&apps).unwrap()),
            ("half written", &|| {
                std::fs::write(&apps, half_written).unwrap()
            }),
            ("unreadable", &|| {
                std::fs::remove_file(&apps).unwrap();
                std::fs::create_dir(&apps).unwrap();
            }),
        ];
        let mut hwnd = 10;
        for (padding, (what, break_it)) in (20..).zip(breakages) {
            let _ = std::fs::remove_dir(&apps);
            std::fs::write(&apps, RULE_FILE).unwrap();
            break_it();
            write_config_naming(&config, &apps, padding);

            for _ in 0..2 {
                let (response, _) = wm.handle_command(Command::ReloadConfiguration);
                let message = response.error_message().unwrap_or_default().to_owned();
                assert!(message.contains(&shown), "{what}: answered {message:?}");
                assert!(
                    message.ends_with(
                        "the rules last read from it stay in force. The rest of the configuration was applied."
                    ),
                    "{what}: {message}"
                );
                assert_eq!(wm.state().default_workspace_padding, padding, "{what}");
                assert_eq!(
                    wm.state().rules.ignore_rules.len(),
                    1,
                    "{what}: the rules went"
                );
                hwnd += 1;
                assert!(!madeup_is_tiled(&mut wm, &platform, hwnd), "{what}");
                let findings = app_rule_findings(&wm);
                assert_eq!(findings.len(), 1, "{what}: {findings:?}");
                assert!(findings[0].contains(&shown), "{what}: {findings:?}");
            }
        }

        // Mended, the reload is an Ok again.
        let _ = std::fs::remove_dir(&apps);
        std::fs::write(&apps, RULE_FILE).unwrap();
        let (response, _) = wm.handle_command(Command::ReloadConfiguration);
        assert!(response.is_ok(), "{:?}", response.error_message());
        assert!(app_rule_findings(&wm).is_empty());

        // Another file that cannot be read brings none of the old rules along.
        let other = apps.with_file_name("other.json");
        write_config_naming(&config, &other, 30);
        let (response, _) = wm.handle_command(Command::ReloadConfiguration);
        let message = response.error_message().unwrap_or_default().to_owned();
        assert!(message.contains(&other.display().to_string()), "{message}");
        assert!(
            message.contains("none of its rules are in force"),
            "{message}"
        );
        assert!(wm.state().rules.ignore_rules.is_empty());
        hwnd += 1;
        assert!(madeup_is_tiled(&mut wm, &platform, hwnd));

        // Named again and still unreadable, the first file's old rules stay gone.
        std::fs::remove_file(&apps).unwrap();
        write_config_naming(&config, &apps, 30);
        let (response, _) = wm.handle_command(Command::ReloadConfiguration);
        assert!(response.error_message().is_some());
        assert!(wm.state().rules.ignore_rules.is_empty());
        let _ = std::fs::remove_dir_all(config.parent().unwrap());
    }

    #[test]
    fn a_start_on_a_rule_file_that_is_not_there_runs_and_the_doctor_says_so() {
        let dir =
            std::env::temp_dir().join(format!("mochi-wm-rule-file-start-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("mochi.json");
        let mistyped = dir.join("aplications.json");
        write_config_naming(&config, &mistyped, 10);
        let platform = Arc::new(FakePlatform::new(vec![window(1, "Editor")]));
        let (tx, rx) = std::sync::mpsc::channel();
        let wm = WindowManager::new(platform, tx, rx, State::new(config.clone(), true))
            .expect("the daemon starts without its rule file");
        assert_eq!(wm.state().default_workspace_padding, 10);
        let findings = app_rule_findings(&wm);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert!(
            findings[0].contains(&mistyped.display().to_string()),
            "{findings:?}"
        );
        assert!(findings[0].contains("could not be read"), "{findings:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn recorded(path: &Path) -> Vec<(isize, Option<HidingBehaviour>, String)> {
        crate::recover::load(path)
            .unwrap()
            .into_iter()
            .map(|entry| (entry.hwnd, entry.behaviour, entry.class))
            .collect()
    }

    #[test]
    fn a_window_is_written_down_before_it_is_hidden() {
        for behaviour in [
            HidingBehaviour::Cloak,
            HidingBehaviour::Hide,
            HidingBehaviour::Minimize,
        ] {
            let path = record_path("before-hiding");
            let (mut wm, platform) = manager(vec![window(1, "A")]);
            wm.core.window_hiding_behaviour = behaviour;
            *wm.hidden.lock().unwrap() = Hidden::with_record(path.clone());
            platform.watch_record(&path);
            wm.handle_command(Command::FocusWorkspace { index: 1 });
            assert_eq!(
                platform.record_seen.lock().unwrap().first(),
                Some(&1),
                "{behaviour:?}: nothing on disk while the window goes off screen"
            );
            let class = window(1, "A").class;
            assert_eq!(recorded(&path), [(1, Some(behaviour), class)]);
        }
    }

    #[test]
    fn a_hide_that_fails_leaves_the_record_as_it_was() {
        let path = record_path("failed-hide");
        let (mut wm, platform) = manager(vec![window(1, "A")]);
        *wm.hidden.lock().unwrap() = Hidden::with_record(path.clone());
        platform.shell_away.lock().unwrap().push(Hwnd(1));
        platform.unhidable.lock().unwrap().push(Hwnd(1));

        wm.hide_window(Hwnd(1));
        assert_eq!(recorded(&path), [], "a window on screen is called hidden");

        // As left by a session before: another way, and another identity.
        {
            let mut hidden = wm.hidden.lock().unwrap();
            hidden.identify(Hwnd(1), 7, "Before");
            hidden.hide(Hwnd(1), HidingBehaviour::Minimize);
        }
        let before = [(1, Some(HidingBehaviour::Minimize), "Before".to_owned())];
        wm.hide_window(Hwnd(1));
        assert_eq!(recorded(&path), before);
    }

    #[test]
    fn a_window_that_stays_hidden_stays_in_the_record() {
        for behaviour in [HidingBehaviour::Hide, HidingBehaviour::Minimize] {
            let path = record_path("stays-hidden");
            let (mut wm, platform) = manager(vec![window(1, "A")]);
            wm.core.window_hiding_behaviour = behaviour;
            *wm.hidden.lock().unwrap() = Hidden::with_record(path.clone());
            wm.hide_window(Hwnd(1));
            platform.stays_hidden.lock().unwrap().push(Hwnd(1));

            wm.show_window(Hwnd(1));
            assert!(wm.we_hid(Hwnd(1)), "{behaviour:?}: a switch forgot it");
            restore(platform.as_ref(), &wm.hidden);
            assert_eq!(
                recorded(&path).len(),
                1,
                "{behaviour:?}: the stop forgot it"
            );
            let left = crate::recover::recover(platform.as_ref(), &path);
            assert!(left.back.is_empty(), "{behaviour:?}: it is not back");
            assert_eq!(
                left.unfinished.len(),
                1,
                "{behaviour:?}: the start forgot it"
            );

            platform.stays_hidden.lock().unwrap().clear();
            let back = crate::recover::recover(platform.as_ref(), &path);
            assert_eq!(back.back, [Hwnd(1)], "{behaviour:?}");
        }
    }

    #[test]
    fn a_window_that_stays_hidden_and_outranks_mochi_is_let_go() {
        for behaviour in [HidingBehaviour::Hide, HidingBehaviour::Minimize] {
            let path = record_path("stays-hidden-elevated");
            let (mut wm, platform) = manager(vec![window(1, "A")]);
            wm.core.window_hiding_behaviour = behaviour;
            *wm.hidden.lock().unwrap() = Hidden::with_record(path.clone());
            wm.hide_window(Hwnd(1));
            let entries = std::fs::read(&path).unwrap();
            platform.stays_hidden.lock().unwrap().push(Hwnd(1));
            change(&platform, 1, |w| w.exe.clear());

            restore(platform.as_ref(), &wm.hidden);
            assert_eq!(recorded(&path), [], "{behaviour:?}: the stop");
            std::fs::write(&path, entries).unwrap();
            let left = crate::recover::recover(platform.as_ref(), &path);
            assert!(left.unfinished.is_empty(), "{behaviour:?}: the start");
        }
    }

    #[test]
    fn a_window_shown_again_on_another_virtual_desktop_is_back() {
        for behaviour in [HidingBehaviour::Hide, HidingBehaviour::Minimize] {
            let path = record_path("other-desktop");
            let (mut wm, platform) = manager(vec![window(1, "A")]);
            wm.core.window_hiding_behaviour = behaviour;
            *wm.hidden.lock().unwrap() = Hidden::with_record(path.clone());
            wm.hide_window(Hwnd(1));
            change(&platform, 1, |w| w.cloaked = true);
            restore(platform.as_ref(), &wm.hidden);
            assert_eq!(recorded(&path), [], "{behaviour:?}");
        }
    }

    /// A crash record path of its own, emptied before the test runs.
    fn record_path(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("mochi-wm-{name}.json"));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn a_window_that_is_only_faded_is_written_to_the_crash_record() {
        // A faded window is on screen and translucent. A hard kill leaves it
        // that way, and nothing else on the desktop knows why.
        let path = record_path("faded");
        let mut hidden = Hidden::with_record(path.clone());
        hidden.fade(Hwnd(7));

        let entries = crate::recover::load(&path).expect("the record did not parse");
        assert_eq!(
            entries.len(),
            1,
            "a faded window left nothing behind, so nothing will ever make it opaque again"
        );
        assert!(entries[0].faded);
        assert_eq!(entries[0].behaviour, None, "it was never taken off screen");

        // Another window coming back must not take the alpha record with it.
        hidden.hide(Hwnd(8), HidingBehaviour::Cloak);
        hidden.show(Hwnd(8));
        let entries = crate::recover::load(&path).expect("the record did not parse");
        assert_eq!(
            entries.len(),
            1,
            "showing one window erased the record of another that is still faded"
        );
        assert_eq!(entries[0].hwnd, 7);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_record_written_before_the_faded_only_shape_still_parses() {
        let path = record_path("old-shape");
        std::fs::write(
            &path,
            br#"[{"hwnd":1,"pid":4,"class":"C","behaviour":"Cloak","faded":false}]"#,
        )
        .unwrap();
        let entries = crate::recover::load(&path).expect("an existing record stopped parsing");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].behaviour, Some(HidingBehaviour::Cloak));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_crash_record_outlives_the_restore_of_the_first_window() {
        // The console close path is killed by the OS after a fixed timeout, so
        // a record erased before the loop starts loses every window that did
        // not get its turn.
        let path = record_path("restore-order");
        let platform = Arc::new(FakePlatform::new(vec![]));
        let hidden = Mutex::new(Hidden::with_record(path.clone()));
        {
            let mut list = hidden.lock().unwrap();
            list.hide(Hwnd(1), HidingBehaviour::Cloak);
            list.hide(Hwnd(2), HidingBehaviour::Cloak);
        }
        platform.watch_record(&path);

        restore(platform.as_ref(), &hidden);
        assert_eq!(
            platform.record_seen.lock().unwrap().as_slice(),
            [2, 2],
            "the record was emptied before a single window had been put back"
        );
        assert!(
            !path.exists(),
            "the record survived a restore that dealt with everything in it"
        );
        assert!(hidden.lock().unwrap().is_empty());
    }

    #[test]
    fn a_window_the_restore_could_not_put_back_stays_in_the_record() {
        let path = record_path("restore-failure");
        let platform = Arc::new(FakePlatform::new(vec![]));
        platform.cannot_be_restored(Hwnd(2));
        let hidden = Mutex::new(Hidden::with_record(path.clone()));
        {
            let mut list = hidden.lock().unwrap();
            list.identify(Hwnd(2), 4242, "Chrome_WidgetWin_1");
            list.hide(Hwnd(1), HidingBehaviour::Cloak);
            list.hide(Hwnd(2), HidingBehaviour::Cloak);
        }

        restore(platform.as_ref(), &hidden);
        let entries = crate::recover::load(&path).expect("the record did not parse");
        assert_eq!(
            entries.iter().map(|entry| entry.hwnd).collect::<Vec<_>>(),
            vec![2],
            "the window that could not be uncloaked was forgotten, and nothing \
             else will ever bring it back"
        );
        assert_eq!(entries[0].pid, 4242, "it was written back without its name");
        assert_eq!(hidden.lock().unwrap().len(), 1);
        let _ = std::fs::remove_file(&path);
    }

    // -----------------------------------------------------------------
    // scratchpads
    // -----------------------------------------------------------------

    /// The command a scratchpad in these tests is started with.
    const SCRATCH_COMMAND: &str = "wt.exe -w new --title scratch --suppressApplicationTitle";

    /// A scratchpad called `term` for the window titled `scratch`.
    fn scratch_pad() -> mochi_core::config::ScratchpadConfig {
        mochi_core::config::ScratchpadConfig {
            name: "term".into(),
            rule: titled("scratch"),
            command: Some(SCRATCH_COMMAND.into()),
            width: None,
            height: None,
            hide_on_focus_loss: None,
        }
    }

    /// A window of its own process, so focus loss can tell it from others.
    fn process_window(hwnd: isize, title: &str, pid: u32) -> WindowInfo {
        WindowInfo {
            pid,
            ..window(hwnd, title)
        }
    }

    /// A manager with an editor tiled and the `term` scratchpad configured.
    fn scratch_manager(windows: Vec<WindowInfo>) -> (WindowManager, Arc<FakePlatform>) {
        let (mut wm, platform) = manager_focused_on(windows, Hwnd(1));
        wm.set_scratchpads(vec![scratch_pad()]);
        (wm, platform)
    }

    fn toggle(wm: &mut WindowManager) -> Response {
        wm.handle_command(Command::ToggleScratchpad {
            name: "term".into(),
        })
        .0
    }

    fn cloak_calls(platform: &FakePlatform, hwnd: Hwnd) -> Vec<bool> {
        platform
            .cloaks
            .lock()
            .unwrap()
            .iter()
            .filter(|(h, _)| *h == hwnd)
            .map(|&(_, on)| on)
            .collect()
    }

    /// Where the default 0.6 by 0.5 scratchpad lands on the main screen's
    /// work area of 3840 by 2112.
    const CENTRED_ON_MAIN: Rect = Rect::new(768, 528, 3072, 1584);

    #[test]
    fn a_scratchpad_comes_out_of_the_layout_and_is_shown_centred_and_focused() {
        let (mut wm, platform) = scratch_manager(vec![
            process_window(1, "Editor", 10),
            process_window(2, "scratch", 20),
        ]);
        assert!(
            wm.state().is_managed(window_id(Hwnd(2))),
            "tiled to begin with"
        );

        assert_eq!(toggle(&mut wm), Response::Ok);
        assert!(
            !wm.state().is_managed(window_id(Hwnd(2))),
            "a scratchpad kept its tile, so the layout has a hole where it floats"
        );
        assert_eq!(wm.state().all_window_ids().count(), 1);
        assert_eq!(platform.rect_of(Hwnd(2)), Some(CENTRED_ON_MAIN));
        assert_eq!(platform.focused.lock().unwrap().last(), Some(&Hwnd(2)));
        assert!(!wm.we_hid(Hwnd(2)));
    }

    #[test]
    fn toggling_a_scratchpad_cloaks_it_on_the_record_and_brings_it_back() {
        let (mut wm, platform) = scratch_manager(vec![
            process_window(1, "Editor", 10),
            process_window(2, "scratch", 20),
        ]);
        let path = record_path("mochi96s-scratchpad-toggle");
        *wm.hidden.lock().unwrap() = Hidden::with_record(path.clone());

        toggle(&mut wm);
        platform.cloaks.lock().unwrap().clear();

        assert_eq!(toggle(&mut wm), Response::Ok);
        assert_eq!(cloak_calls(&platform, Hwnd(2)), [true]);
        assert!(wm.we_hid(Hwnd(2)), "the hide was not written down");
        let entries = crate::recover::load(&path).expect("the record did not parse");
        assert_eq!(
            entries
                .iter()
                .map(|entry| (entry.hwnd, entry.behaviour, entry.pid))
                .collect::<Vec<_>>(),
            [(2, Some(HidingBehaviour::Cloak), 20)],
            "a hard kill now would leave the scratchpad cloaked with nothing naming it"
        );
        assert_eq!(
            platform.focused.lock().unwrap().last(),
            Some(&Hwnd(1)),
            "the keyboard stayed on a window that went off screen"
        );

        assert_eq!(toggle(&mut wm), Response::Ok);
        assert_eq!(cloak_calls(&platform, Hwnd(2)), [true, false]);
        assert!(!wm.we_hid(Hwnd(2)));
        assert!(
            crate::recover::load(&path).is_none_or(|entries| entries.is_empty()),
            "the record still names a scratchpad that is back on screen"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_hidden_scratchpad_is_put_back_by_the_restore_hook_and_by_restore_windows() {
        let (mut wm, platform) = scratch_manager(vec![
            process_window(1, "Editor", 10),
            process_window(2, "scratch", 20),
        ]);
        toggle(&mut wm);
        toggle(&mut wm);
        assert!(wm.we_hid(Hwnd(2)));

        // What the panic hook, `mochic stop` and the console close run.
        restore(platform.as_ref(), &wm.hidden());
        assert_eq!(cloak_calls(&platform, Hwnd(2)).last(), Some(&false));
        assert!(!wm.we_hid(Hwnd(2)));

        // Back on screen, so the next toggle hides it again, and this time
        // the escape hatch finds it.
        toggle(&mut wm);
        assert!(wm.we_hid(Hwnd(2)));
        assert_eq!(wm.handle_command(Command::RestoreWindows).0, Response::Ok);
        assert_eq!(cloak_calls(&platform, Hwnd(2)).last(), Some(&false));
        assert!(!wm.we_hid(Hwnd(2)));
    }

    #[test]
    fn a_cancelled_session_end_hides_the_scratchpad_again() {
        let (mut wm, platform) = scratch_manager(vec![
            process_window(1, "Editor", 10),
            process_window(2, "scratch", 20),
        ]);
        toggle(&mut wm);
        toggle(&mut wm);
        restore(platform.as_ref(), &wm.hidden());
        assert!(!wm.we_hid(Hwnd(2)));

        wm.on_event(Event::SessionEndCancelled);
        assert!(wm.we_hid(Hwnd(2)), "the scratchpad stayed on screen");
    }

    #[test]
    fn a_scratchpad_stays_on_screen_across_a_workspace_switch() {
        let (mut wm, platform) = scratch_manager(vec![
            process_window(1, "Editor", 10),
            process_window(2, "scratch", 20),
        ]);
        toggle(&mut wm);
        platform.cloaks.lock().unwrap().clear();

        wm.handle_command(Command::FocusWorkspace { index: 1 });
        assert_eq!(cloak_calls(&platform, Hwnd(1)), [true]);
        assert!(
            cloak_calls(&platform, Hwnd(2)).is_empty(),
            "the workspace switch took the scratchpad with it"
        );
        wm.handle_command(Command::FocusWorkspace { index: 0 });
        assert!(cloak_calls(&platform, Hwnd(2)).is_empty());
    }

    #[test]
    fn a_scratchpad_with_no_window_starts_its_command_once_and_claims_what_opens() {
        let (mut wm, platform) = scratch_manager(vec![process_window(1, "Editor", 10)]);

        assert_eq!(toggle(&mut wm), Response::Ok);
        assert_eq!(*wm.launched.lock().unwrap(), [SCRATCH_COMMAND]);
        assert_eq!(toggle(&mut wm), Response::Ok);
        assert_eq!(
            wm.launched.lock().unwrap().len(),
            1,
            "a second press while the first copy was starting started another"
        );

        // Windows Terminal opens under its own name and takes the title after.
        platform
            .windows
            .lock()
            .unwrap()
            .push(process_window(5, "Windows Terminal", 50));
        wm.on_window_event(WindowEventKind::Created, Hwnd(5));
        assert!(
            wm.state().is_managed(window_id(Hwnd(5))),
            "tiled until it matches"
        );

        platform
            .windows
            .lock()
            .unwrap()
            .iter_mut()
            .find(|w| w.hwnd == Hwnd(5))
            .unwrap()
            .title = "scratch".into();
        wm.on_window_event(WindowEventKind::NameChange, Hwnd(5));
        assert!(
            !wm.state().is_managed(window_id(Hwnd(5))),
            "the started window stayed in the layout once it had its title"
        );
        assert_eq!(platform.rect_of(Hwnd(5)), Some(CENTRED_ON_MAIN));
        assert_eq!(platform.focused.lock().unwrap().last(), Some(&Hwnd(5)));

        // First match only: a second window of the same title is tiled.
        platform
            .windows
            .lock()
            .unwrap()
            .push(process_window(6, "scratch", 60));
        wm.on_window_event(WindowEventKind::Created, Hwnd(6));
        assert!(wm.state().is_managed(window_id(Hwnd(6))));
    }

    #[test]
    fn a_scratchpad_command_that_did_not_start_is_an_error_and_is_tried_again() {
        let (mut wm, _platform) = scratch_manager(vec![process_window(1, "Editor", 10)]);
        wm.launch_fails
            .store(true, std::sync::atomic::Ordering::Relaxed);

        assert_eq!(
            toggle(&mut wm).error_message(),
            Some("the scratchpad command could not be started")
        );
        assert!(wm.scratchpads[0].launched.is_none());
        assert_eq!(
            toggle(&mut wm).error_message(),
            Some("the scratchpad command could not be started"),
            "a second press answered as if the first start were still under way"
        );
        assert_eq!(wm.launched.lock().unwrap().len(), 2);

        wm.launch_fails
            .store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(toggle(&mut wm), Response::Ok);
        assert!(wm.scratchpads[0].launched.is_some());
        assert_eq!(wm.launched.lock().unwrap().len(), 3);
    }

    /// A launch time the scratchpad's wait is over for.
    fn past_the_wait() -> std::time::Instant {
        std::time::Instant::now()
            .checked_sub(SCRATCHPAD_LAUNCH_WINDOW + std::time::Duration::from_secs(1))
            .expect("the clock goes back that far")
    }

    fn scratchpad_findings(wm: &WindowManager) -> Vec<String> {
        let Response::Doctor { doctor } = wm.diagnose() else {
            panic!("doctor answered with the wrong kind of response");
        };
        doctor["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["kind"] == "scratchpad-no-window")
            .map(|f| f["detail"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn a_scratchpad_command_that_brought_no_window_is_an_error_and_is_started_again() {
        let (mut wm, platform) = scratch_manager(vec![process_window(1, "Editor", 10)]);
        let other = mochi_core::config::ScratchpadConfig {
            name: "notes".into(),
            rule: titled("notes"),
            command: Some("notepad.exe".into()),
            ..scratch_pad()
        };
        wm.set_scratchpads(vec![scratch_pad(), other]);
        assert_eq!(toggle(&mut wm), Response::Ok);
        assert_eq!(toggle(&mut wm), Response::Ok, "while it starts");
        assert!(scratchpad_findings(&wm).is_empty());

        for runs in 2..4 {
            wm.scratchpads[0].launched = Some(past_the_wait());
            let findings = scratchpad_findings(&wm);
            assert_eq!(findings.len(), 1, "{findings:?}");
            assert!(findings[0].contains(SCRATCH_COMMAND), "{findings:?}");

            let message = toggle(&mut wm)
                .error_message()
                .unwrap_or_default()
                .to_owned();
            assert!(
                message.contains("brought no window that matches"),
                "{message:?}"
            );
            assert!(
                message.contains(&format!("{SCRATCH_COMMAND:?}")),
                "{message}"
            );
            assert!(message.contains(r#""id":"scratch""#), "{message}");
            assert_eq!(wm.launched.lock().unwrap().len(), runs, "not tried again");

            // The new run has its own wait, with no second copy.
            assert_eq!(toggle(&mut wm), Response::Ok);
            assert_eq!(wm.launched.lock().unwrap().len(), runs);
            assert!(scratchpad_findings(&wm).is_empty());
        }

        // A window that matches after all is taken by the next press, without an error.
        wm.scratchpads[0].launched = Some(past_the_wait());
        platform
            .windows
            .lock()
            .unwrap()
            .push(process_window(5, "scratch", 50));
        assert_eq!(toggle(&mut wm), Response::Ok);
        assert_eq!(wm.scratchpads[0].hwnd, Some(Hwnd(5)));
        assert_eq!(wm.launched.lock().unwrap().len(), 3);
        assert!(scratchpad_findings(&wm).is_empty());
    }

    #[test]
    fn a_scratchpad_command_mended_in_the_file_is_not_blamed_for_the_last_run() {
        let (mut wm, _platform) = scratch_manager(vec![process_window(1, "Editor", 10)]);
        assert_eq!(toggle(&mut wm), Response::Ok);
        wm.scratchpads[0].launched = Some(past_the_wait());

        // The same entry read again keeps what is wrong with it.
        wm.set_scratchpads(vec![scratch_pad()]);
        assert_eq!(scratchpad_findings(&wm).len(), 1);

        let mended = mochi_core::config::ScratchpadConfig {
            command: Some("wt.exe --title scratch".into()),
            ..scratch_pad()
        };
        wm.set_scratchpads(vec![mended]);
        assert!(scratchpad_findings(&wm).is_empty());
        assert_eq!(toggle(&mut wm), Response::Ok);
        assert_eq!(wm.launched.lock().unwrap().len(), 2);

        // While the mended command starts, a reload does not start another copy.
        wm.set_scratchpads(vec![scratch_pad()]);
        assert_eq!(toggle(&mut wm), Response::Ok);
        assert_eq!(wm.launched.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_window_that_matches_when_it_opens_is_never_tiled() {
        let (mut wm, platform) = scratch_manager(vec![process_window(1, "Editor", 10)]);
        toggle(&mut wm);
        platform.clear_history();

        platform
            .windows
            .lock()
            .unwrap()
            .push(process_window(5, "scratch", 50));
        wm.on_window_event(WindowEventKind::Created, Hwnd(5));
        assert!(!wm.state().is_managed(window_id(Hwnd(5))));
        assert_eq!(wm.state().all_window_ids().count(), 1);
        assert_eq!(platform.rect_of(Hwnd(5)), Some(CENTRED_ON_MAIN));
    }

    #[test]
    fn a_closed_scratchpad_is_started_again_by_the_next_toggle() {
        let (mut wm, platform) = scratch_manager(vec![
            process_window(1, "Editor", 10),
            process_window(2, "scratch", 20),
        ]);
        toggle(&mut wm);
        toggle(&mut wm);
        assert!(wm.we_hid(Hwnd(2)));

        platform
            .windows
            .lock()
            .unwrap()
            .retain(|w| w.hwnd != Hwnd(2));
        wm.on_window_event(WindowEventKind::Destroyed, Hwnd(2));
        assert!(
            !wm.we_hid(Hwnd(2)),
            "a dead handle stayed in the record, for the next window to inherit"
        );

        assert_eq!(toggle(&mut wm), Response::Ok);
        assert_eq!(*wm.launched.lock().unwrap(), [SCRATCH_COMMAND]);
    }

    #[test]
    fn a_scratchpad_showing_on_another_screen_is_moved_here_not_hidden() {
        let (mut wm, platform) = manager_on_focused_on(
            vec![
                process_window(1, "Editor", 10),
                process_window(2, "scratch", 20),
            ],
            vec![main_screen(), portrait_screen()],
            Hwnd(1),
        );
        wm.set_scratchpads(vec![scratch_pad()]);
        toggle(&mut wm);
        assert_eq!(platform.rect_of(Hwnd(2)), Some(CENTRED_ON_MAIN));

        wm.handle_command(Command::FocusMonitor { index: 1 });
        platform.cloaks.lock().unwrap().clear();
        assert_eq!(toggle(&mut wm), Response::Ok);
        assert!(
            cloak_calls(&platform, Hwnd(2)).is_empty(),
            "a toggle on the other screen hid it instead of bringing it over"
        );
        let rect = platform.rect_of(Hwnd(2)).unwrap();
        assert!(
            portrait_screen().work_area.contains_rect(&rect),
            "{rect:?} is not on the portrait screen"
        );
    }

    #[test]
    fn a_scratchpad_crossing_to_a_screen_at_another_dpi_is_placed_again_once_visible() {
        let (mut wm, platform) = manager_on_focused_on(
            vec![
                process_window(1, "Editor", 10),
                process_window(2, "scratch", 20),
            ],
            vec![main_screen(), portrait_screen()],
            Hwnd(1),
        );
        wm.set_scratchpads(vec![scratch_pad()]);
        let placed = |platform: &FakePlatform| {
            platform
                .history
                .lock()
                .unwrap()
                .iter()
                .filter(|(hwnd, _)| *hwnd == Hwnd(2))
                .count()
        };

        // Hidden, then summoned on the screen it is already on: once.
        toggle(&mut wm);
        toggle(&mut wm);
        platform.clear_history();
        toggle(&mut wm);
        assert_eq!(placed(&platform), 1, "placed twice with no DPI change");

        // Hidden, then summoned on the portrait screen at 96 DPI: twice.
        toggle(&mut wm);
        wm.handle_command(Command::FocusMonitor { index: 1 });
        platform.clear_history();
        toggle(&mut wm);
        assert_eq!(
            placed(&platform),
            2,
            "the window was not placed again after crossing to another DPI"
        );
    }

    #[test]
    fn a_paused_daemon_refuses_every_scratchpad_command() {
        let (mut wm, platform) = scratch_manager(vec![
            process_window(1, "Editor", 10),
            process_window(2, "scratch", 20),
        ]);
        wm.handle_command(Command::TogglePause);
        platform.clear_history();
        for command in [
            Command::ToggleScratchpad {
                name: "term".into(),
            },
            Command::ScratchpadClaim {
                name: "term".into(),
            },
            Command::ScratchpadRelease {
                name: "term".into(),
            },
        ] {
            let name = command.name();
            assert_eq!(
                wm.handle_command(command).0.error_message(),
                Some(PAUSED),
                "{name} answered while paused"
            );
        }
        assert!(platform.rect_of(Hwnd(2)).is_none());
        assert!(wm.launched.lock().unwrap().is_empty());
    }

    #[test]
    fn a_scratchpad_the_file_does_not_name_is_an_error() {
        let (mut wm, _) = scratch_manager(vec![process_window(1, "Editor", 10)]);
        let (response, _) = wm.handle_command(Command::ToggleScratchpad {
            name: "notes".into(),
        });
        assert!(response.error_message().is_some());
        assert!(wm.launched.lock().unwrap().is_empty());
    }

    #[test]
    fn losing_the_focus_to_another_application_hides_the_scratchpad_but_not_to_its_own_dialog() {
        let (mut wm, platform) = scratch_manager(vec![
            process_window(1, "Editor", 10),
            process_window(2, "scratch", 20),
            process_window(3, "Settings", 20),
        ]);
        toggle(&mut wm);
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(2));

        wm.on_window_event(WindowEventKind::Foreground, Hwnd(3));
        assert!(!wm.we_hid(Hwnd(2)), "its own dialog hid the scratchpad");

        wm.on_window_event(WindowEventKind::Foreground, Hwnd(2));
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
        assert!(wm.we_hid(Hwnd(2)), "another application took the focus");
        assert_eq!(cloak_calls(&platform, Hwnd(2)), [true]);
    }

    #[test]
    fn a_scratchpad_that_asks_to_stay_keeps_its_place_when_the_focus_moves() {
        let (mut wm, _) = manager_focused_on(
            vec![
                process_window(1, "Editor", 10),
                process_window(2, "scratch", 20),
            ],
            Hwnd(1),
        );
        wm.set_scratchpads(vec![mochi_core::config::ScratchpadConfig {
            hide_on_focus_loss: Some(false),
            ..scratch_pad()
        }]);
        toggle(&mut wm);
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(2));
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
        assert!(!wm.we_hid(Hwnd(2)));
    }

    #[test]
    fn claiming_takes_the_focused_window_and_releasing_gives_it_back_to_the_layout() {
        let (mut wm, platform) = manager_focused_on(
            vec![
                process_window(1, "Editor", 10),
                process_window(2, "Notes", 20),
            ],
            Hwnd(2),
        );
        wm.set_scratchpads(vec![scratch_pad()]);

        let (response, _) = wm.handle_command(Command::ScratchpadClaim {
            name: "term".into(),
        });
        assert_eq!(response, Response::Ok);
        assert!(!wm.state().is_managed(window_id(Hwnd(2))));
        assert_eq!(platform.rect_of(Hwnd(2)), Some(CENTRED_ON_MAIN));

        // Hidden, and then released: it has to come back on screen and tiled.
        toggle(&mut wm);
        assert!(wm.we_hid(Hwnd(2)));
        let (response, _) = wm.handle_command(Command::ScratchpadRelease {
            name: "term".into(),
        });
        assert_eq!(response, Response::Ok);
        assert!(
            !wm.we_hid(Hwnd(2)),
            "released while hidden, and left hidden"
        );
        assert!(wm.state().is_managed(window_id(Hwnd(2))));
        assert_eq!(wm.state().all_window_ids().count(), 2);

        // Released for good: it does not match, so the toggle starts the
        // command instead of taking the window straight back.
        toggle(&mut wm);
        assert!(wm.state().is_managed(window_id(Hwnd(2))));
        assert_eq!(*wm.launched.lock().unwrap(), [SCRATCH_COMMAND]);
    }

    #[test]
    fn a_window_that_runs_as_administrator_is_refused_as_a_scratchpad() {
        let elevated = WindowInfo {
            exe: String::new(),
            ..process_window(2, "scratch", 20)
        };
        let (mut wm, platform) =
            manager_focused_on(vec![process_window(1, "Editor", 10), elevated], Hwnd(2));
        wm.set_scratchpads(vec![scratch_pad()]);
        platform.clear_history();

        let (response, _) = wm.handle_command(Command::ScratchpadClaim {
            name: "term".into(),
        });
        assert_eq!(response.error_message(), Some(SCRATCHPAD_ELEVATED));
        assert_eq!(
            toggle(&mut wm).error_message(),
            Some(SCRATCHPAD_ELEVATED),
            "a toggle found the elevated window and started a second copy"
        );
        assert!(wm.launched.lock().unwrap().is_empty());
        assert!(platform.rect_of(Hwnd(2)).is_none());
    }

    #[test]
    fn why_names_the_scratchpad_holding_the_window_in_front() {
        let (mut wm, _) = scratch_manager(vec![
            process_window(1, "Editor", 10),
            process_window(2, "scratch", 20),
        ]);
        toggle(&mut wm);
        let (Response::Why { why }, _) = wm.handle_command(Command::Why) else {
            panic!("why did not answer with an explanation");
        };
        assert_eq!(why["managed"], false);
        assert_eq!(why["reason"], "scratchpad");
        assert_eq!(why["scratchpad"], "term");
    }

    #[test]
    fn a_claim_under_manage_class_leaves_every_other_class_alone() {
        let (mut wm, platform) = manager_focused_on(
            vec![
                process_window(1, "Editor", 10),
                process_window(2, "Notes", 20),
            ],
            Hwnd(2),
        );
        wm.set_scratchpads(vec![scratch_pad()]);
        wm.manage_classes = vec!["MochiTestWindow".into()];
        platform.clear_history();

        let (response, _) = wm.handle_command(Command::ScratchpadClaim {
            name: "term".into(),
        });
        assert!(response.error_message().is_some());
        assert!(platform.rect_of(Hwnd(2)).is_none());
        assert!(wm.state().is_managed(window_id(Hwnd(2))));
    }

    #[test]
    fn a_matching_window_on_a_hidden_workspace_is_taken_rather_than_started_again() {
        let (mut wm, platform) = scratch_manager(vec![
            process_window(1, "Editor", 10),
            process_window(2, "scratch", 20),
        ]);
        // Both go off screen with their workspace, and the fake reports the
        // cloak the way Windows does.
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        for window in platform.windows.lock().unwrap().iter_mut() {
            window.cloaked = true;
        }
        assert!(wm.we_hid(Hwnd(2)));

        assert_eq!(toggle(&mut wm), Response::Ok);
        assert!(
            wm.launched.lock().unwrap().is_empty(),
            "a second copy was started while the first sat on a hidden workspace"
        );
        assert!(!wm.state().is_managed(window_id(Hwnd(2))));
        assert!(!wm.we_hid(Hwnd(2)), "it was taken and left off screen");
        assert_eq!(cloak_calls(&platform, Hwnd(2)).last(), Some(&false));
    }

    #[test]
    fn a_matching_window_the_user_unmanaged_is_taken_rather_than_started_again() {
        let (mut wm, _) = scratch_manager(vec![
            process_window(1, "Editor", 10),
            process_window(2, "scratch", 20),
        ]);
        wm.foreground = Some(Hwnd(2));
        assert_eq!(wm.handle_command(Command::Unmanage).0, Response::Ok);

        assert_eq!(toggle(&mut wm), Response::Ok);
        assert!(
            wm.launched.lock().unwrap().is_empty(),
            "a second copy was started while the first was open and unmanaged"
        );
        assert_eq!(wm.scratchpad_holding(Hwnd(2)), Some(0));
    }

    #[test]
    fn a_reload_that_drops_a_scratchpad_gives_its_hidden_window_back() {
        let (mut wm, platform) = scratch_manager(vec![
            process_window(1, "Editor", 10),
            process_window(2, "scratch", 20),
        ]);
        toggle(&mut wm);
        toggle(&mut wm);
        assert!(wm.we_hid(Hwnd(2)));

        wm.set_scratchpads(Vec::new());
        assert!(!wm.we_hid(Hwnd(2)));
        assert_eq!(cloak_calls(&platform, Hwnd(2)).last(), Some(&false));
        assert!(wm.state().is_managed(window_id(Hwnd(2))));
    }

    #[test]
    fn a_reload_that_only_pads_a_scratchpad_name_keeps_its_window() {
        let (mut wm, _) = scratch_manager(vec![
            process_window(1, "Editor", 10),
            process_window(2, "scratch", 20),
        ]);
        toggle(&mut wm);
        toggle(&mut wm);
        assert!(wm.we_hid(Hwnd(2)));

        // A toggle already finds the pad by its trimmed name.
        wm.set_scratchpads(vec![mochi_core::config::ScratchpadConfig {
            name: "term ".into(),
            ..scratch_pad()
        }]);
        assert!(wm.we_hid(Hwnd(2)), "the hidden window was given back");
        assert!(!wm.state().is_managed(window_id(Hwnd(2))));
        assert_eq!(wm.scratchpad_holding(Hwnd(2)), Some(0));

        assert_eq!(toggle(&mut wm), Response::Ok);
        assert!(
            wm.launched.lock().unwrap().is_empty(),
            "a second copy was started"
        );
        assert!(!wm.we_hid(Hwnd(2)));
    }

    /// The window drops its title bar and covers the whole of `screen`, the
    /// way a borderless game or a video in F11 does.
    fn goes_fullscreen(platform: &FakePlatform, hwnd: Hwnd, screen: Rect) {
        let mut windows = platform.windows.lock().unwrap();
        let window = windows.iter_mut().find(|w| w.hwnd == hwnd).unwrap();
        window.style = style::WS_VISIBLE | style::WS_POPUP;
        window.rect = screen;
        window.frame = screen;
    }

    /// And gets its title bar back, in a window of its own size.
    fn leaves_fullscreen(platform: &FakePlatform, hwnd: Hwnd) {
        let mut windows = platform.windows.lock().unwrap();
        let window = windows.iter_mut().find(|w| w.hwnd == hwnd).unwrap();
        window.style = style::WS_VISIBLE | style::WS_CAPTION;
        window.rect = Rect::new(0, 0, 800, 600);
        window.frame = Rect::new(0, 0, 800, 600);
    }

    /// Two windows on the 4K screen and one on the portrait screen.
    fn two_screens() -> (WindowManager, Arc<FakePlatform>) {
        manager_on(
            vec![
                window(1, "Game"),
                window(2, "Editor"),
                window_on_portrait(3, "Portrait"),
            ],
            vec![main_screen(), portrait_screen()],
        )
    }

    #[test]
    fn a_window_holding_a_monitor_is_redrawn_after_a_display_change() {
        // A frameless application maximized over a whole screen is held as
        // fullscreen, and it loses its content on a display change all the same.
        let (mut wm, platform) = two_screens();
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));
        assert!(wm.fullscreen.contains_key(&Hwnd(1)));

        wm.on_monitor_event(MonitorEventKind::DisplayChange);
        platform.shows.lock().unwrap().clear();
        wm.on_event(Event::Redraw(Redraw::DisplaysSettled(1)));
        assert!(
            platform
                .shows
                .lock()
                .unwrap()
                .contains(&(Hwnd(1), ShowState::MinimizeNoActivate)),
            "the window holding the monitor was left without its content"
        );
    }

    #[test]
    fn a_retile_leaves_a_fullscreen_window_and_its_monitor_alone() {
        let (mut wm, platform) = two_screens();
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));
        assert!(
            wm.state().is_managed(WindowId(1)),
            "a fullscreen window stays in the model"
        );

        platform.clear_history();
        wm.handle_command(Command::Retile);
        assert_eq!(
            platform.rect_of(Hwnd(1)),
            None,
            "the retile pulled the fullscreen window back into its tile"
        );
        assert_eq!(
            platform.rect_of(Hwnd(2)),
            None,
            "the retile moved a window under the fullscreen one"
        );
        assert_eq!(
            platform.rect_of(Hwnd(3)),
            wm.state().rect_for_window(WindowId(3)),
            "the other monitor should be retiled as usual"
        );
    }

    #[test]
    fn a_fullscreen_window_drops_borders_and_fading_only_on_its_monitor() {
        let (mut wm, platform) = two_screens();
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(3));
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));

        let targets = wm.visuals_targets();
        let drawn: Vec<Hwnd> = targets.tiled.iter().map(|(hwnd, _, _)| *hwnd).collect();
        assert_eq!(
            drawn,
            vec![Hwnd(3)],
            "a border was drawn over the fullscreen monitor, or the other one lost its own"
        );
        assert!(
            !targets.unfocused.contains(&Hwnd(1)) && !targets.unfocused.contains(&Hwnd(2)),
            "a window on the fullscreen monitor is faded: {:?}",
            targets.unfocused
        );
        assert_eq!(targets.focused, Some(Hwnd(3)));
    }

    #[test]
    fn leaving_fullscreen_retiles_that_monitor_once() {
        let (mut wm, platform) = two_screens();
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));

        leaves_fullscreen(&platform, Hwnd(1));
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));

        let deferred = wm
            .rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the monitor was never given back");
        assert!(matches!(deferred, Event::RetileMonitor(1)), "{deferred:?}");
        platform.clear_history();
        wm.on_event(deferred);
        assert_eq!(
            platform.rect_of(Hwnd(1)),
            wm.state().rect_for_window(WindowId(1)),
            "the window did not go back to its tile"
        );
        assert_eq!(
            platform.rect_of(Hwnd(3)),
            None,
            "only the monitor the window let go of is retiled"
        );
        assert!(
            wm.rx
                .recv_timeout(std::time::Duration::from_millis(400))
                .is_err(),
            "the monitor was retiled more than once"
        );
    }

    /// The four windows of the screenshot this was written from, with the
    /// minimum sizes they really answered on the 150% screen, in logical
    /// pixels. Two of them cannot be narrower than 1200 physical pixels, and
    /// the layout used to cut the quarter they shared into two tiles of about
    /// 930 each.
    fn four_stubborn_windows() -> (WindowManager, Arc<FakePlatform>) {
        let platform = Arc::new(FakePlatform::new(vec![
            window(1, "Chat"),
            window(2, "Browser"),
            window(3, "Music"),
            window(4, "Friends"),
        ]));
        platform.insists_on(Hwnd(1), 500, 400);
        platform.insists_on(Hwnd(2), 515, 88);
        platform.insists_on(Hwnd(3), 800, 600);
        platform.insists_on(Hwnd(4), 814, 508);
        manager_over(platform)
    }

    /// The rectangle the layout gives a window, which every test here reads
    /// rather than working out tile sizes of its own.
    fn tile_of(wm: &WindowManager, hwnd: isize) -> Rect {
        wm.state()
            .rect_for_window(WindowId(hwnd))
            .expect("the window has no tile")
    }

    #[test]
    fn windows_that_refuse_to_shrink_are_given_the_room_they_accept() {
        let (wm, platform) = four_stubborn_windows();
        let area = main_screen().work_area;
        let tiles: Vec<(isize, Rect)> = (1..=4).map(|hwnd| (hwnd, tile_of(&wm, hwnd))).collect();
        for &(hwnd, tile) in &tiles {
            let (width, height) = platform
                .minimums
                .lock()
                .unwrap()
                .iter()
                .find(|(other, _)| *other == Hwnd(hwnd))
                .map(|&(_, min)| (min.width * 3 / 2, min.height * 3 / 2))
                .unwrap();
            assert!(
                tile.width() >= width && tile.height() >= height,
                "window {hwnd} was given {tile:?}, smaller than the {width}x{height} it accepts"
            );
            assert!(
                area.contains_rect(&tile),
                "window {hwnd} left the screen: {tile:?}"
            );
            assert_eq!(
                platform.rect_of(Hwnd(hwnd)),
                Some(tile),
                "window {hwnd} was not placed where the layout says"
            );
        }
        for (i, &(a, first)) in tiles.iter().enumerate() {
            for &(b, second) in &tiles[i + 1..] {
                assert!(
                    !first.intersects(&second),
                    "windows {a} and {b} overlap: {first:?} {second:?}"
                );
            }
        }
    }

    #[test]
    fn a_window_is_asked_its_minimum_once_when_it_is_managed() {
        let (mut wm, platform) = four_stubborn_windows();
        assert_eq!(platform.min_size_asks.load(Ordering::SeqCst), 4);
        assert_eq!(
            wm.state().window(WindowId(3)).and_then(|w| w.min_size),
            Some(MinSize {
                width: 800,
                height: 600
            })
        );

        // Moving inside its tile is the flood path, and asks nothing.
        for _ in 0..50 {
            wm.on_window_event(WindowEventKind::LocationChange, Hwnd(3));
        }
        assert_eq!(platform.min_size_asks.load(Ordering::SeqCst), 4);
        assert!(
            wm.rx
                .recv_timeout(MIN_SIZE_SETTLE + std::time::Duration::from_millis(300))
                .is_err(),
            "a window that fits its tile was checked again"
        );
    }

    #[test]
    fn a_window_that_settles_bigger_than_its_tile_is_asked_again_and_given_room() {
        let (mut wm, platform) = manager(vec![
            window(1, "Editor"),
            window(2, "Browser"),
            window(3, "Music"),
        ]);
        // The application raised its minimum after it was first asked, and
        // the window now hangs out of its tile.
        let tile = tile_of(&wm, 3);
        platform.insists_on(Hwnd(3), 1600, 300);
        platform.moves_by_itself(
            Hwnd(3),
            Rect::new(tile.left, tile.top, tile.left + 2400, tile.bottom),
        );
        let asked = platform.min_size_asks.load(Ordering::SeqCst);
        // A settling window raises many location changes; it is checked once.
        for _ in 0..20 {
            wm.on_window_event(WindowEventKind::LocationChange, Hwnd(3));
        }
        assert_eq!(
            platform.min_size_asks.load(Ordering::SeqCst),
            asked,
            "the window was asked on the flood path"
        );

        let check = wm
            .rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the window was never checked");
        assert!(matches!(check, Event::MinSizeCheck(Hwnd(3))), "{check:?}");
        assert!(
            wm.rx
                .recv_timeout(MIN_SIZE_SETTLE + std::time::Duration::from_millis(300))
                .is_err(),
            "the window was checked more than once"
        );

        platform.clear_history();
        wm.on_event(check);
        let tile = tile_of(&wm, 3);
        assert!(
            tile.width() >= 2400,
            "1600 logical pixels on the 150% screen is 2400, the tile is {tile:?}"
        );
        assert_eq!(platform.rect_of(Hwnd(3)), Some(tile), "nothing was retiled");
        assert!(wm.min_size_checks.is_empty());
    }

    #[test]
    fn a_window_bigger_than_its_tile_for_a_known_reason_is_not_retiled() {
        let (mut wm, platform) = four_stubborn_windows();
        // Bigger than its tile, but its minimum is the one Mochi already laid
        // it out around: a drag in progress, or a window that is bigger than
        // what it says it needs. Retiling would change nothing.
        let tile = tile_of(&wm, 4);
        platform.moves_by_itself(
            Hwnd(4),
            Rect::new(tile.left, tile.top, tile.right + 400, tile.bottom + 200),
        );
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(4));
        let check = wm
            .rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the window was never checked");
        platform.clear_history();
        wm.on_event(check);
        assert_eq!(
            platform.rect_of(Hwnd(4)),
            None,
            "an unchanged minimum retiled"
        );
        assert_eq!(tile_of(&wm, 4), tile);
    }

    #[test]
    fn a_window_too_busy_to_answer_keeps_the_minimum_it_gave_before() {
        let (mut wm, platform) = four_stubborn_windows();
        let tile = tile_of(&wm, 4);
        platform.moves_by_itself(
            Hwnd(4),
            Rect::new(tile.left, tile.top, tile.right + 400, tile.bottom),
        );
        // This once it does not answer in time.
        platform
            .minimums
            .lock()
            .unwrap()
            .retain(|(other, _)| *other != Hwnd(4));
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(4));
        let check = wm
            .rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the window was never checked");
        platform.clear_history();
        wm.on_event(check);
        assert_eq!(
            wm.state().window(WindowId(4)).and_then(|w| w.min_size),
            Some(MinSize {
                width: 814,
                height: 508
            }),
            "a missed answer erased what the window said before"
        );
        assert_eq!(
            platform.rect_of(Hwnd(4)),
            None,
            "a missed answer retiled the screen"
        );
        assert_eq!(tile_of(&wm, 4), tile);
    }

    #[test]
    fn retile_asks_every_window_again_and_follows_a_lowered_minimum() {
        let platform = Arc::new(FakePlatform::new(vec![
            window(1, "Editor"),
            window(2, "Browser"),
        ]));
        platform.insists_on(Hwnd(2), 1600, 0);
        let (mut wm, platform) = manager_over(platform);
        let wide = tile_of(&wm, 2).width();
        assert!(wide >= 2400, "1600 logical pixels at 150% is 2400: {wide}");

        // Nothing else ever notices a minimum that went down: the window fits
        // its tile, so it is never bigger than it.
        platform.insists_on(Hwnd(2), 100, 0);
        let _ = wm.handle_command(Command::Retile);
        assert_eq!(
            wm.state().window(WindowId(2)).and_then(|w| w.min_size),
            Some(MinSize {
                width: 100,
                height: 0
            })
        );
        assert!(
            tile_of(&wm, 2).width() < wide,
            "the tile kept the old minimum: {:?}",
            tile_of(&wm, 2)
        );
    }

    #[test]
    fn a_window_whose_minimum_keeps_changing_is_followed_only_a_few_times() {
        let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Browser")]);
        // Every time it is placed it asks for more and grows out of its tile.
        for round in 1..=6 {
            platform.insists_on(Hwnd(2), 1000 + 100 * round, 0);
            let tile = tile_of(&wm, 2);
            platform.moves_by_itself(
                Hwnd(2),
                Rect::new(tile.left, tile.top, tile.right + 500, tile.bottom),
            );
            wm.on_window_event(WindowEventKind::LocationChange, Hwnd(2));
            let check = wm
                .rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("the window was never checked");
            wm.on_event(check);
        }
        assert_eq!(
            wm.state()
                .window(WindowId(2))
                .and_then(|w| w.min_size)
                .map(|min| min.width),
            Some(1000 + 100 * i32::try_from(MIN_SIZE_CHANGES).unwrap()),
            "only the first answers are laid out"
        );
    }

    #[test]
    fn a_drop_inside_its_own_tile_does_not_swap_even_where_windows_overlap() {
        // Two windows that each need 1400 logical pixels, 2100 on the 150%
        // screen, cannot both fit: each is grown out of its tile and they
        // overlap in the middle.
        let platform = Arc::new(FakePlatform::new(vec![
            window(1, "Editor"),
            window(2, "Browser"),
        ]));
        platform.insists_on(Hwnd(1), 1400, 0);
        platform.insists_on(Hwnd(2), 1400, 0);
        let (mut wm, platform) = manager_over(platform);
        let workspace = wm.state().workspace(0, 0).unwrap();
        let (placed, tiles) = (
            workspace.latest_layout().to_vec(),
            workspace.latest_tiles().to_vec(),
        );
        assert!(
            placed[0].intersects(&placed[1]),
            "meant to overlap: {placed:?}"
        );
        let order = |wm: &WindowManager| {
            wm.state()
                .workspace(0, 0)
                .unwrap()
                .containers()
                .iter()
                .filter_map(mochi_core::model::Container::focused_window_id)
                .collect::<Vec<_>>()
        };
        let before = order(&wm);

        // Let go of window 2 inside the overlap but on its own tile.
        let x = tiles[1].left + 10;
        assert!(
            placed[0].contains(x, 500),
            "the point is meant to be in the overlap"
        );
        platform.points_at(x, 500);
        wm.on_window_event(WindowEventKind::MoveSizeEnd, Hwnd(2));
        assert_eq!(order(&wm), before, "a drop on its own tile swapped");

        // Let go of it on window 1's own tile, and they do swap.
        platform.points_at(tiles[0].left + 10, 500);
        wm.on_window_event(WindowEventKind::MoveSizeEnd, Hwnd(2));
        assert_ne!(order(&wm), before, "a drop on the other tile did not swap");
    }

    #[test]
    fn a_drop_while_paused_leaves_the_tile_order_alone() {
        let (mut wm, platform) = manager_focused_on(
            vec![window(1, "One"), window(2, "Two"), window(3, "Three")],
            Hwnd(1),
        );
        let before = ring_order(&wm);
        let workspace = wm.state().workspace(0, 0).unwrap();
        let onto =
            workspace.latest_tiles()[workspace.container_idx_for_window(WindowId(2)).unwrap()];
        wm.handle_command(Command::TogglePause);

        // Let go of window 3 on window 2's tile while window 1 has the focus.
        platform.points_at(onto.left + 10, onto.top + 10);
        wm.on_window_event(WindowEventKind::MoveSizeEnd, Hwnd(3));
        assert_eq!(ring_order(&wm), before, "a paused drop swapped two tiles");

        wm.handle_command(Command::TogglePause);
        assert_eq!(ring_order(&wm), before, "unpausing swapped two tiles");
    }

    #[test]
    fn a_tile_dropped_on_a_covered_monitor_snaps_back() {
        for maximize in [true, false] {
            let (mut wm, platform) = manager_on(
                vec![
                    window(1, "Main"),
                    window_on_portrait(2, "Portrait"),
                    window_on_portrait(3, "Covering"),
                ],
                vec![main_screen(), portrait_screen()],
            );
            assert_eq!(
                wm.state().cross_monitor_move_behaviour,
                mochi_core::model::MoveBehaviour::Swap
            );
            assert_eq!(wm.state().locate_window(WindowId(3)), Some((1, 0)));
            wm.on_window_event(WindowEventKind::Foreground, Hwnd(3));
            if maximize {
                wm.handle_command(Command::ToggleMaximize);
            } else {
                wm.handle_command(Command::ToggleMonocle);
            }
            let side = wm.state().workspace(1, 0).unwrap();
            assert!(side.is_maximized() == maximize && side.is_monocle() != maximize);

            platform.moves_by_itself(Hwnd(1), Rect::new(4000, 100, 4800, 700));
            platform.points_at(4400, 400);
            platform.clear_history();
            wm.on_window_event(WindowEventKind::MoveSizeEnd, Hwnd(1));

            assert_eq!(wm.state().locate_window(WindowId(1)), Some((0, 0)));
            let placed = platform.rect_of(Hwnd(1));
            assert!(
                placed.is_some_and(|rect| main_screen().work_area.contains_rect(&rect)),
                "left where it fell, placed {placed:?}"
            );
        }
    }

    #[test]
    fn a_monocle_window_dropped_on_another_monitor_snaps_back() {
        let (mut wm, platform) = manager_on(
            vec![
                window(1, "Main"),
                window(2, "Other"),
                window_on_portrait(3, "Portrait"),
            ],
            vec![main_screen(), portrait_screen()],
        );
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
        wm.handle_command(Command::ToggleMonocle);
        assert!(wm.state().workspace(0, 0).unwrap().is_monocle());

        platform.moves_by_itself(Hwnd(1), Rect::new(4000, 100, 4800, 700));
        platform.points_at(4400, 400);
        platform.clear_history();
        wm.on_window_event(WindowEventKind::MoveSizeEnd, Hwnd(1));

        assert_eq!(wm.state().locate_window(WindowId(1)), Some((0, 0)));
        let placed = platform.rect_of(Hwnd(1));
        assert!(
            placed.is_some_and(|rect| main_screen().work_area.contains_rect(&rect)),
            "left where it fell, placed {placed:?}"
        );
    }

    /// The tiles of the first workspace, by the window each one shows.
    fn tile_order(wm: &WindowManager) -> Vec<WindowId> {
        wm.state()
            .workspace(0, 0)
            .unwrap()
            .containers()
            .iter()
            .filter_map(mochi_core::model::Container::focused_window_id)
            .collect()
    }

    #[test]
    fn a_tile_resized_over_its_neighbour_does_not_swap() {
        let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Browser")]);
        let before = tile_order(&wm);
        let (mine, theirs) = (tile_of(&wm, 1), tile_of(&wm, 2));
        let y = (mine.top + mine.bottom) / 2;
        // The grip on the side that faces the neighbour, pulled 400 pixels
        // into its tile; the cursor lets go on the new edge.
        let (resized, x) = if mine.right <= theirs.left {
            let right = theirs.left + 400;
            (Rect { right, ..mine }, right - 1)
        } else {
            let left = theirs.right - 400;
            (Rect { left, ..mine }, left)
        };
        assert!(
            theirs.contains(x, y),
            "the drop is meant to be on the neighbour"
        );

        platform.moves_by_itself(Hwnd(1), mine);
        wm.on_window_event(WindowEventKind::MoveSizeStart, Hwnd(1));
        platform.moves_by_itself(Hwnd(1), resized);
        platform.points_at(x, y);
        platform.clear_history();
        wm.on_window_event(WindowEventKind::MoveSizeEnd, Hwnd(1));
        assert_eq!(tile_order(&wm), before, "a resize swapped the two tiles");
        let placed = platform.rect_of(Hwnd(1));
        assert!(
            placed.is_some_and(|rect| !rect.contains(x, y)),
            "left over the neighbour, placed {placed:?}"
        );

        // The same window carried whole onto the neighbour still swaps.
        let carried = Rect::new(mine.left + x - mine.right, mine.top, x, mine.bottom);
        platform.moves_by_itself(Hwnd(1), mine);
        wm.on_window_event(WindowEventKind::MoveSizeStart, Hwnd(1));
        platform.moves_by_itself(Hwnd(1), carried);
        wm.on_window_event(WindowEventKind::MoveSizeEnd, Hwnd(1));
        assert_ne!(
            tile_order(&wm),
            before,
            "a drag onto the neighbour did not swap"
        );
    }

    #[test]
    fn only_a_grip_counts_as_a_resize() {
        let tile = Rect::new(0, 0, 1000, 800);
        assert!(was_resized(tile, Rect::new(0, 0, 1400, 800)), "right edge");
        assert!(
            was_resized(tile, Rect::new(-200, -100, 1000, 800)),
            "top left corner"
        );
        assert!(
            !was_resized(tile, Rect::new(300, 0, 1300, 800)),
            "carried sideways"
        );
        assert!(
            !was_resized(tile, Rect::new(4000, 100, 4667, 633)),
            "carried onto a monitor of another DPI"
        );
        assert!(!was_resized(tile, tile), "let go where it was");
    }

    #[test]
    fn a_tile_resized_onto_another_monitor_stays_on_its_own() {
        let (mut wm, platform) = manager_on(
            vec![window(1, "Main"), window_on_portrait(2, "Portrait")],
            vec![main_screen(), portrait_screen()],
        );
        let mine = tile_of(&wm, 1);
        let resized = Rect {
            right: 4100,
            ..mine
        };
        platform.moves_by_itself(Hwnd(1), mine);
        wm.on_window_event(WindowEventKind::MoveSizeStart, Hwnd(1));
        platform.moves_by_itself(Hwnd(1), resized);
        platform.points_at(4099, 500);
        wm.on_window_event(WindowEventKind::MoveSizeEnd, Hwnd(1));

        assert_eq!(wm.state().locate_window(WindowId(1)), Some((0, 0)));
        assert_eq!(wm.state().locate_window(WindowId(2)), Some((1, 0)));
    }

    #[test]
    fn a_window_that_fitted_itself_in_the_meantime_is_left_alone() {
        let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Browser")]);
        let tile = tile_of(&wm, 2);
        platform.moves_by_itself(
            Hwnd(2),
            Rect::new(tile.left, tile.top, tile.right + 500, tile.bottom),
        );
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(2));
        let check = wm
            .rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the window was never checked");
        // It was only passing through: an animation, a redraw, a drag.
        platform.moves_by_itself(Hwnd(2), tile);
        platform.insists_on(Hwnd(2), 5000, 5000);
        let asked = platform.min_size_asks.load(Ordering::SeqCst);
        wm.on_event(check);
        assert_eq!(
            platform.min_size_asks.load(Ordering::SeqCst),
            asked,
            "a window back in its tile was asked anyway"
        );
        assert_eq!(
            wm.state().window(WindowId(2)).and_then(|w| w.min_size),
            None
        );
    }

    #[test]
    fn a_window_that_closes_while_it_is_being_checked_is_forgotten() {
        let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Browser")]);
        let tile = tile_of(&wm, 2);
        platform.moves_by_itself(
            Hwnd(2),
            Rect::new(tile.left, tile.top, tile.right + 500, tile.bottom),
        );
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(2));
        assert!(wm.min_size_checks.contains(&Hwnd(2)));

        platform
            .windows
            .lock()
            .unwrap()
            .retain(|w| w.hwnd != Hwnd(2));
        wm.on_window_event(WindowEventKind::Destroyed, Hwnd(2));
        assert!(
            !wm.min_size_checks.contains(&Hwnd(2)),
            "a dead handle was kept, and Windows hands handles out again"
        );

        let check = wm
            .rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the check was never sent");
        platform.clear_history();
        wm.on_event(check);
        assert_eq!(
            platform.rect_of(Hwnd(1)),
            None,
            "a dead window retiled the screen"
        );
    }

    #[test]
    fn a_floating_window_bigger_than_anything_is_never_checked() {
        let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Browser")]);
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(2));
        let changes = wm.core.toggle_float().unwrap();
        wm.apply_changes(changes);
        platform.moves_by_itself(Hwnd(2), Rect::new(0, 0, 3840, 2112));
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(2));
        assert!(
            wm.min_size_checks.is_empty(),
            "a floating window has no tile"
        );
    }

    /// A window that is not of the browser engine family.
    fn notepad(hwnd: isize, title: &str) -> WindowInfo {
        WindowInfo {
            class: "Notepad".into(),
            exe: "notepad.exe".into(),
            ..window(hwnd, title)
        }
    }

    /// Waits for the step of a redraw the manager sent itself, skipping the rest.
    fn next_redraw_step(wm: &WindowManager, wanted: fn(&Redraw) -> bool) -> Redraw {
        loop {
            let event = wm
                .rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("the redraw never sent its next step");
            if let Event::Redraw(step) = event
                && wanted(&step)
            {
                return step;
            }
        }
    }

    #[test]
    fn a_display_change_redraws_the_browser_engine_windows_once_it_has_settled() {
        let (mut wm, platform) = manager(vec![window(1, "Browser"), notepad(2, "Notes")]);
        // Switching a screen on arrives as a burst, and only the last change
        // of it may act.
        wm.on_monitor_event(MonitorEventKind::DisplayChange);
        wm.on_monitor_event(MonitorEventKind::DisplayChange);
        platform.shows.lock().unwrap().clear();

        wm.on_event(Event::Redraw(Redraw::DisplaysSettled(1)));
        assert!(
            platform.shows.lock().unwrap().is_empty(),
            "an earlier change of the burst redrew"
        );

        wm.on_event(Event::Redraw(Redraw::DisplaysSettled(2)));
        assert_eq!(
            *platform.shows.lock().unwrap(),
            vec![(Hwnd(1), ShowState::MinimizeNoActivate)],
            "only the browser engine window is minimized"
        );

        // The minimize comes back as an event, and it is Mochi's own.
        wm.on_window_event(WindowEventKind::MinimizeStart, Hwnd(1));
        assert!(
            wm.state().is_managed(WindowId(1)),
            "the redraw cost the window its tile"
        );

        let restore = next_redraw_step(&wm, |step| matches!(step, Redraw::Restore(_)));
        wm.on_event(Event::Redraw(restore));
        assert_eq!(
            platform.shows.lock().unwrap().last(),
            Some(&(Hwnd(1), ShowState::RestoreNoActivate))
        );
        wm.on_window_event(WindowEventKind::MinimizeEnd, Hwnd(1));
        assert!(wm.state().is_managed(WindowId(1)));
    }

    /// A game holding a screen drops out of it when the keyboard leaves, which
    /// is a display change, which would be the next redraw. So a redraw touches
    /// the keyboard at no point: not by activating and not by handing it back.
    #[test]
    fn a_redraw_never_touches_the_keyboard() {
        let (mut wm, platform) = manager(vec![notepad(2, "Game"), window(1, "Browser")]);
        wm.on_monitor_event(MonitorEventKind::DisplayChange);
        platform.shows.lock().unwrap().clear();
        platform.focused.lock().unwrap().clear();

        wm.on_event(Event::Redraw(Redraw::DisplaysSettled(1)));
        wm.on_window_event(WindowEventKind::MinimizeStart, Hwnd(1));
        let restore = next_redraw_step(&wm, |step| matches!(step, Redraw::Restore(_)));
        wm.on_event(Event::Redraw(restore));
        wm.on_window_event(WindowEventKind::MinimizeEnd, Hwnd(1));

        assert_eq!(
            *platform.shows.lock().unwrap(),
            vec![
                (Hwnd(1), ShowState::MinimizeNoActivate),
                (Hwnd(1), ShowState::RestoreNoActivate),
            ],
            "the redraw used a state that activates the window"
        );
        assert!(
            platform.focused.lock().unwrap().is_empty(),
            "the redraw moved the keyboard"
        );
    }

    /// A busy window has both calls of the redraw still queued when the restore
    /// goes out, so its minimize reports in after the redraw is over. That one
    /// is still Mochi's own, and the next one is the user's.
    #[test]
    fn a_minimize_reporting_in_after_the_redraw_keeps_the_tile() {
        let (mut wm, _platform) = manager(vec![window(1, "Browser")]);
        wm.on_monitor_event(MonitorEventKind::DisplayChange);
        wm.on_event(Event::Redraw(Redraw::DisplaysSettled(1)));
        let restore = next_redraw_step(&wm, |step| matches!(step, Redraw::Restore(_)));
        wm.on_event(Event::Redraw(restore));

        wm.on_window_event(WindowEventKind::MinimizeStart, Hwnd(1));
        assert!(
            wm.state().is_managed(WindowId(1)),
            "the late event cost the window its tile"
        );
        wm.on_window_event(WindowEventKind::MinimizeEnd, Hwnd(1));

        wm.on_window_event(WindowEventKind::MinimizeStart, Hwnd(1));
        assert!(
            !wm.state().is_managed(WindowId(1)),
            "the user's own minimize was taken for Mochi's"
        );
    }

    /// A busy window has not even run its minimize when the restore goes out.
    /// A restore that activates could land after the user moved on.
    #[test]
    fn a_maximized_window_whose_minimize_has_not_landed_gets_the_restore_that_does_not_activate() {
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Browser"), notepad(2, "Notes")], Hwnd(1));
        platform.user_maximizes(Hwnd(1));
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));

        wm.on_monitor_event(MonitorEventKind::DisplayChange);
        wm.on_event(Event::Redraw(Redraw::DisplaysSettled(1)));
        let restore = next_redraw_step(&wm, |step| matches!(step, Redraw::Restore(_)));
        wm.on_event(Event::Redraw(restore));

        assert_eq!(
            platform.shows.lock().unwrap().last(),
            Some(&(Hwnd(1), ShowState::RestoreNoActivate)),
            "a restore that activates went to a window that had not answered"
        );
    }

    /// The browser in front is maximized when the displays change. The redraw
    /// puts it down and back up, and it comes back as the user left it.
    #[test]
    fn a_maximized_window_in_front_comes_out_of_the_redraw_maximized() {
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Browser"), notepad(2, "Notes")], Hwnd(1));
        platform.user_maximizes(Hwnd(1));
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));
        assert!(is_maximized_here(&wm), "the model did not follow");
        platform.focused.lock().unwrap().clear();

        wm.on_monitor_event(MonitorEventKind::DisplayChange);
        wm.on_event(Event::Redraw(Redraw::DisplaysSettled(1)));
        wm.on_window_event(WindowEventKind::MinimizeStart, Hwnd(1));
        let restore = next_redraw_step(&wm, |step| matches!(step, Redraw::Restore(_)));
        wm.on_event(Event::Redraw(restore));
        wm.on_window_event(WindowEventKind::MinimizeEnd, Hwnd(1));
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));

        assert!(
            platform.is_maximized(Hwnd(1)),
            "it came back at its normal size"
        );
        assert!(is_maximized_here(&wm), "the model lost the maximize");
        assert!(
            platform.focused.lock().unwrap().is_empty(),
            "the redraw moved the keyboard"
        );
    }

    /// While the redraw has the maximized window down, it moves and reads as
    /// not maximized. That is Mochi's own minimize, not the user's restore.
    #[test]
    fn a_maximized_window_down_for_the_redraw_keeps_its_maximize_in_the_model() {
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Browser"), notepad(2, "Notes")], Hwnd(1));
        platform.user_maximizes(Hwnd(1));
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));
        assert!(
            wm.we_hid(Hwnd(2)),
            "the maximize left the other window in view"
        );

        wm.on_monitor_event(MonitorEventKind::DisplayChange);
        wm.on_event(Event::Redraw(Redraw::DisplaysSettled(1)));
        wm.on_window_event(WindowEventKind::MinimizeStart, Hwnd(1));
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));

        assert!(
            is_maximized_here(&wm),
            "the redraw's minimize ended the maximize"
        );
        assert!(
            wm.we_hid(Hwnd(2)),
            "the window behind the maximize came out"
        );
    }

    /// A maximized browser in front of its tiles, with a second window on the
    /// other screen and a floating one over the browser.
    fn maximized_browser_beside_another_screen() -> (WindowManager, Arc<FakePlatform>) {
        let mut dialog = notepad(4, "Dialog");
        dialog.rect = Rect::new(100, 100, 500, 400);
        dialog.frame = dialog.rect;
        let mut other = window_on_portrait(3, "Other");
        other.class = "Notepad".to_owned();
        let (mut wm, platform) = manager_on(
            vec![window(1, "Browser"), notepad(2, "Notes"), other, dialog],
            vec![main_screen(), portrait_screen()],
        );
        floats_by_hand(&mut wm, 4);
        in_front(&platform, 1);
        sends(&mut wm, WindowEventKind::Foreground, 1);
        platform.user_maximizes(Hwnd(1));
        sends(&mut wm, WindowEventKind::LocationChange, 1);
        assert!(is_maximized_here(&wm), "the model did not follow");
        assert!(wm.we_hid(Hwnd(2)), "the maximize left the tile behind it");
        (wm, platform)
    }

    /// The redraw ran out without the keyboard on the browser, which is at its
    /// normal size now. `front` is the window the user is in.
    fn assert_the_maximize_is_over(wm: &WindowManager, platform: &FakePlatform, front: isize) {
        assert!(!platform.is_maximized(Hwnd(1)), "it came back maximized");
        assert!(!is_maximized_here(wm), "the model kept the maximize");
        assert!(!wm.we_hid(Hwnd(2)), "the window behind it stayed hidden");
        assert_eq!(wm.state().focused_window_id(), Some(WindowId(front)));
        assert!(
            platform.focused.lock().unwrap().is_empty(),
            "the redraw moved the keyboard"
        );
    }

    /// The user clicks a window on the other screen while the redraw has the
    /// maximized browser down.
    #[test]
    fn a_maximized_window_left_during_the_redraw_ends_its_maximize_in_the_model() {
        let (mut wm, platform) = maximized_browser_beside_another_screen();
        wm.on_monitor_event(MonitorEventKind::DisplayChange);
        wm.on_event(Event::Redraw(Redraw::DisplaysSettled(1)));
        sends(&mut wm, WindowEventKind::MinimizeStart, 1);
        in_front(&platform, 3);
        sends(&mut wm, WindowEventKind::Foreground, 3);
        platform.focused.lock().unwrap().clear();

        let restore = next_redraw_step(&wm, |step| matches!(step, Redraw::Restore(_)));
        wm.on_event(Event::Redraw(restore));
        sends(&mut wm, WindowEventKind::MinimizeEnd, 1);
        sends(&mut wm, WindowEventKind::LocationChange, 1);

        assert_the_maximize_is_over(&wm, &platform, 3);
    }

    /// The maximized browser did not have the keyboard when the displays
    /// changed: it was on the other screen, or in a floating window over it.
    #[test]
    fn a_maximized_window_without_the_keyboard_ends_its_maximize_in_the_model_after_the_redraw() {
        for front in [3, 4] {
            let (mut wm, platform) = maximized_browser_beside_another_screen();
            in_front(&platform, front);
            sends(&mut wm, WindowEventKind::Foreground, front);
            assert!(is_maximized_here(&wm), "the click ended the maximize");
            platform.focused.lock().unwrap().clear();

            wm.on_monitor_event(MonitorEventKind::DisplayChange);
            wm.on_event(Event::Redraw(Redraw::DisplaysSettled(1)));
            sends(&mut wm, WindowEventKind::MinimizeStart, 1);
            let restore = next_redraw_step(&wm, |step| matches!(step, Redraw::Restore(_)));
            wm.on_event(Event::Redraw(restore));
            sends(&mut wm, WindowEventKind::MinimizeEnd, 1);
            sends(&mut wm, WindowEventKind::LocationChange, 1);

            assert_the_maximize_is_over(&wm, &platform, front);
        }
    }

    #[test]
    fn a_cloak_reporting_in_after_the_switch_back_keeps_the_tile() {
        for hiding in [HidingBehaviour::Cloak, HidingBehaviour::Hide] {
            let (mut wm, _platform) = manager(vec![window(1, "One")]);
            wm.core.window_hiding_behaviour = hiding;
            wm.handle_command(Command::FocusWorkspace { index: 1 });
            wm.handle_command(Command::FocusWorkspace { index: 0 });

            for kind in [WindowEventKind::Cloaked, WindowEventKind::Hidden] {
                wm.on_window_event(kind, Hwnd(1));
                assert!(
                    wm.state().is_managed(WindowId(1)),
                    "a late {kind:?} under {hiding:?} cost the window its tile"
                );
            }
        }
    }

    /// The same with hiding by minimizing: there and back before a busy window
    /// got to report that it went.
    #[test]
    fn a_minimize_reporting_in_after_the_switch_back_keeps_the_tile() {
        let (mut wm, _platform) = manager(vec![window(1, "One")]);
        wm.core.window_hiding_behaviour = HidingBehaviour::Minimize;
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        wm.handle_command(Command::FocusWorkspace { index: 0 });

        wm.on_window_event(WindowEventKind::MinimizeStart, Hwnd(1));
        assert!(
            wm.state().is_managed(WindowId(1)),
            "the late event cost the window its tile"
        );
    }

    #[test]
    fn an_engine_window_off_screen_during_a_display_change_is_redrawn_when_shown() {
        let (mut wm, platform) = manager(vec![window(1, "Browser")]);
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        wm.on_monitor_event(MonitorEventKind::DisplayChange);
        platform.shows.lock().unwrap().clear();

        wm.on_event(Event::Redraw(Redraw::DisplaysSettled(1)));
        assert!(
            platform.shows.lock().unwrap().is_empty(),
            "a window Mochi holds off screen was minimized while hidden"
        );

        wm.handle_command(Command::FocusWorkspace { index: 0 });
        let shown = next_redraw_step(&wm, |step| matches!(step, Redraw::Shown(_)));
        assert_eq!(shown, Redraw::Shown(Hwnd(1)));
        wm.on_event(Event::Redraw(shown));
        assert_eq!(
            *platform.shows.lock().unwrap(),
            vec![(Hwnd(1), ShowState::MinimizeNoActivate)],
            "the window was not redrawn when it came back"
        );
    }

    #[test]
    fn a_paused_manager_redraws_nothing_after_a_display_change() {
        let (mut wm, platform) = manager(vec![window(1, "Browser")]);
        wm.handle_command(Command::TogglePause);
        wm.on_monitor_event(MonitorEventKind::DisplayChange);
        platform.shows.lock().unwrap().clear();

        wm.on_event(Event::Redraw(Redraw::DisplaysSettled(1)));
        assert!(platform.shows.lock().unwrap().is_empty());
    }

    #[test]
    fn leaving_a_pause_does_not_pull_a_fullscreen_game_back() {
        // Game mode ends by unpausing, and unpausing retiles everything.
        let (mut wm, platform) = two_screens();
        wm.handle_command(Command::TogglePause);
        assert!(wm.state().is_paused);

        // The game goes fullscreen while tiling is paused.
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));

        platform.clear_history();
        wm.handle_command(Command::TogglePause);
        assert!(!wm.state().is_paused);
        assert_eq!(
            platform.rect_of(Hwnd(1)),
            None,
            "leaving the pause pulled the fullscreen game into its tile"
        );
        assert_eq!(
            platform.rect_of(Hwnd(3)),
            wm.state().rect_for_window(WindowId(3)),
            "the other monitor should be tiled again"
        );
    }

    #[test]
    fn a_window_that_appears_fullscreen_is_not_tiled() {
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);
        platform.windows.lock().unwrap().push(window(2, "Game"));
        goes_fullscreen(&platform, Hwnd(2), main_screen().size);

        platform.clear_history();
        wm.on_window_event(WindowEventKind::Created, Hwnd(2));
        assert!(wm.state().is_managed(WindowId(2)), "it joins the model");
        assert_eq!(
            platform.rect_of(Hwnd(2)),
            None,
            "a window that opened fullscreen was pulled into a tile"
        );
        assert_eq!(wm.fullscreen.get(&Hwnd(2)), Some(&0));
    }

    /// Lets the monitor go after `hwnd` left fullscreen and runs the retile
    /// that follows, with the moves before it forgotten.
    fn give_back_after_fullscreen(wm: &mut WindowManager, platform: &FakePlatform, hwnd: Hwnd) {
        leaves_fullscreen(platform, hwnd);
        wm.on_window_event(WindowEventKind::LocationChange, hwnd);
        let deferred = wm
            .rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the monitor was never given back");
        assert!(matches!(deferred, Event::RetileMonitor(_)), "{deferred:?}");
        platform.clear_history();
        wm.on_event(deferred);
    }

    #[test]
    fn a_window_opening_behind_a_fullscreen_window_does_not_take_the_focus() {
        let (mut wm, platform) = manager(vec![window(1, "Game"), window(2, "Editor")]);
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
        assert!(wm.fullscreen.contains_key(&Hwnd(1)));

        platform.windows.lock().unwrap().push(window(3, "Chat"));
        platform.focused.lock().unwrap().clear();
        wm.on_window_event(WindowEventKind::Created, Hwnd(3));

        assert!(wm.state().is_managed(WindowId(3)), "it joins the model");
        assert!(
            platform.focused.lock().unwrap().is_empty(),
            "a new window was pulled over the fullscreen one: {:?}",
            platform.focused.lock().unwrap()
        );
        assert_eq!(platform.desktop_focus.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_window_opening_behind_a_fullscreen_window_mochi_does_not_manage_waits() {
        // An elevated game: Mochi never managed it, and only its shape says it
        // has the screen.
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);
        platform
            .windows
            .lock()
            .unwrap()
            .insert(0, window(9, "Game"));
        goes_fullscreen(&platform, Hwnd(9), main_screen().size);
        assert!(!wm.state().is_managed(WindowId(9)));

        platform.windows.lock().unwrap().push(window(3, "Chat"));
        platform.focused.lock().unwrap().clear();
        wm.on_window_event(WindowEventKind::Created, Hwnd(3));

        assert!(wm.state().is_managed(WindowId(3)), "it joins the model");
        assert!(
            platform.focused.lock().unwrap().is_empty(),
            "a new window was pulled over the fullscreen one: {:?}",
            platform.focused.lock().unwrap()
        );
        assert_eq!(platform.desktop_focus.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_user_still_moves_the_focus_past_a_fullscreen_window() {
        let (mut wm, platform) = two_screens();
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
        platform.focused.lock().unwrap().clear();

        wm.handle_command(Command::FocusMonitor { index: 1 });

        assert_eq!(
            *platform.focused.lock().unwrap(),
            vec![Hwnd(3)],
            "a key the user pressed was held back by the fullscreen window"
        );
    }

    #[test]
    fn a_window_that_opens_fullscreen_stays_out_of_the_layout_after() {
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);
        platform.windows.lock().unwrap().push(window(2, "Game"));
        goes_fullscreen(&platform, Hwnd(2), main_screen().size);
        wm.on_window_event(WindowEventKind::Created, Hwnd(2));

        // A display mode change at start drops the game out of fullscreen for
        // a moment.
        give_back_after_fullscreen(&mut wm, &platform, Hwnd(2));
        assert_eq!(
            platform.rect_of(Hwnd(2)),
            None,
            "the game was pulled into a tile when it left fullscreen"
        );
        assert!(wm.state().is_managed(WindowId(2)), "it stays in the model");
    }

    #[test]
    fn a_window_that_goes_fullscreen_as_it_opens_stays_out_of_the_layout_after() {
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);
        platform.windows.lock().unwrap().push(window(2, "Game"));
        wm.on_window_event(WindowEventKind::Created, Hwnd(2));
        assert!(platform.rect_of(Hwnd(2)).is_some(), "it was tiled first");

        goes_fullscreen(&platform, Hwnd(2), main_screen().size);
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(2));
        give_back_after_fullscreen(&mut wm, &platform, Hwnd(2));
        assert_eq!(
            platform.rect_of(Hwnd(2)),
            None,
            "the game was pulled into a tile when it left fullscreen"
        );
    }

    #[test]
    fn a_window_that_goes_fullscreen_long_after_it_opened_goes_back_to_its_tile() {
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);
        platform.windows.lock().unwrap().push(window(2, "Browser"));
        wm.on_window_event(WindowEventKind::Created, Hwnd(2));
        let long_ago = std::time::Instant::now()
            .checked_sub(DISPLAY_SETTLE * 2)
            .expect("the machine has been up for longer than that");
        wm.appeared.insert(Hwnd(2), long_ago);

        // A video put into fullscreen and back.
        goes_fullscreen(&platform, Hwnd(2), main_screen().size);
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(2));
        give_back_after_fullscreen(&mut wm, &platform, Hwnd(2));
        assert_eq!(
            platform.rect_of(Hwnd(2)),
            wm.state().rect_for_window(WindowId(2)),
            "the window did not go back to its tile"
        );
    }

    #[test]
    fn a_window_that_opened_fullscreen_still_floats_after_a_minimize() {
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);
        platform.windows.lock().unwrap().push(window(2, "Game"));
        goes_fullscreen(&platform, Hwnd(2), main_screen().size);
        wm.on_window_event(WindowEventKind::Created, Hwnd(2));

        // Switching away from a game that owns the display minimizes it.
        wm.on_window_event(WindowEventKind::MinimizeStart, Hwnd(2));
        assert!(!wm.state().is_managed(WindowId(2)));
        let released = wm
            .rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the minimize never gave the monitor back");
        wm.on_event(released);
        wm.on_window_event(WindowEventKind::MinimizeEnd, Hwnd(2));
        assert!(wm.state().is_managed(WindowId(2)), "it came back");

        give_back_after_fullscreen(&mut wm, &platform, Hwnd(2));
        assert_eq!(
            platform.rect_of(Hwnd(2)),
            None,
            "the game was pulled into a tile after it came back from a minimize"
        );
    }

    fn change(platform: &FakePlatform, hwnd: isize, change: impl Fn(&mut WindowInfo)) {
        let mut windows = platform.windows.lock().unwrap();
        change(windows.iter_mut().find(|w| w.hwnd == Hwnd(hwnd)).unwrap());
    }

    fn minimize_and_restore(wm: &mut WindowManager, platform: &FakePlatform, hwnd: isize) {
        change(platform, hwnd, |w| w.minimized = true);
        wm.on_window_event(WindowEventKind::MinimizeStart, Hwnd(hwnd));
        change(platform, hwnd, |w| w.minimized = false);
        wm.on_window_event(WindowEventKind::MinimizeEnd, Hwnd(hwnd));
    }

    /// Notes floats by a rule and holds the focus, Editor is tiled.
    fn notes_floating_by_rule() -> (WindowManager, Arc<FakePlatform>) {
        let (mut wm, platform) = manager(vec![window(1, "Notes"), window(2, "Editor")]);
        wm.push_rule(RuleDecision::Float, titled("Notes"));
        wm.reapply_rules();
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
        assert!(wm.is_floating(WindowId(1)));
        (wm, platform)
    }

    #[test]
    fn a_window_floated_by_hand_still_floats_after_a_minimize() {
        let (mut wm, platform) = manager(vec![window(1, "Calc"), window(2, "Editor")]);
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
        wm.handle_command(Command::ToggleFloat);
        assert!(wm.is_floating(WindowId(1)));
        minimize_and_restore(&mut wm, &platform, 1);
        assert!(wm.state().is_managed(WindowId(1)));
        assert!(wm.is_floating(WindowId(1)), "it came back as a tile");

        // The second toggle by hand takes the first one back.
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
        wm.handle_command(Command::ToggleFloat);
        minimize_and_restore(&mut wm, &platform, 1);
        assert!(!wm.is_floating(WindowId(1)), "it came back floating");
    }

    #[test]
    fn a_window_tiled_by_hand_is_not_floated_by_a_rule_again() {
        let (mut wm, platform) = notes_floating_by_rule();
        wm.handle_command(Command::ToggleFloat);
        assert!(!wm.is_floating(WindowId(1)));

        change(&platform, 1, |w| w.title = "Notes, page 2".into());
        wm.push_rule(RuleDecision::Float, titled("Notes, page 2"));
        wm.on_window_event(WindowEventKind::NameChange, Hwnd(1));
        assert!(!wm.is_floating(WindowId(1)), "a new title floated it");
        wm.reapply_rules();
        assert!(!wm.is_floating(WindowId(1)), "a new rule floated it");
        minimize_and_restore(&mut wm, &platform, 1);
        assert!(!wm.is_floating(WindowId(1)), "a minimize floated it");

        wm.push_rule(RuleDecision::Ignore, titled("Notes, page 2"));
        wm.reapply_rules();
        assert!(
            !wm.state().is_managed(WindowId(1)),
            "an ignore rule still wins"
        );
    }

    #[test]
    fn a_float_rule_that_starts_to_match_still_floats() {
        let (mut wm, platform) = manager(vec![window(1, "Start"), window(2, "Editor")]);
        wm.push_rule(RuleDecision::Float, titled("Notes"));
        change(&platform, 1, |w| w.title = "Notes".into());
        wm.on_window_event(WindowEventKind::NameChange, Hwnd(1));
        assert!(wm.is_floating(WindowId(1)));
    }

    #[test]
    fn a_rule_that_floats_a_maximized_window_on_a_hidden_workspace_leaves_it_off_screen() {
        for behaviour in [HidingBehaviour::Minimize, HidingBehaviour::Hide] {
            let (mut wm, platform) = manager(vec![window(1, "Notes"), window(2, "Editor")]);
            wm.core.window_hiding_behaviour = behaviour;
            wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
            wm.handle_command(Command::ToggleMaximize);
            wm.handle_command(Command::FocusWorkspace { index: 1 });
            assert!(wm.we_hid(Hwnd(1)), "{behaviour:?}");

            wm.push_rule(RuleDecision::Float, titled("Notes"));
            wm.reapply_rules();
            assert!(wm.is_floating(WindowId(1)), "{behaviour:?}");
            let info = platform.window_info(Hwnd(1)).unwrap();
            assert!(
                info.minimized || !info.visible,
                "{behaviour:?}: a window of a workspace not in view came on screen"
            );
        }
    }

    /// A maximized window, floated by a rule while its workspace was left.
    fn notes_floated_while_away(behaviour: HidingBehaviour) -> (WindowManager, Arc<FakePlatform>) {
        let (mut wm, platform) = manager(vec![window(1, "Notes"), window(2, "Editor")]);
        wm.core.window_hiding_behaviour = behaviour;
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
        wm.handle_command(Command::ToggleMaximize);
        platform.user_maximizes(Hwnd(1));
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        wm.push_rule(RuleDecision::Float, titled("Notes"));
        wm.reapply_rules();
        assert!(wm.is_floating(WindowId(1)), "{behaviour:?}");
        platform.shows.lock().unwrap().clear();
        (wm, platform)
    }

    fn restores_of(platform: &FakePlatform, hwnd: isize) -> usize {
        platform
            .shows
            .lock()
            .unwrap()
            .iter()
            .filter(|(other, state)| {
                *other == Hwnd(hwnd)
                    && matches!(state, ShowState::Restore | ShowState::RestoreNoActivate)
            })
            .count()
    }

    #[test]
    fn a_maximize_released_by_a_rule_while_put_away_is_undone_when_the_window_comes_back() {
        for behaviour in [HidingBehaviour::Minimize, HidingBehaviour::Hide] {
            let (mut wm, platform) = notes_floated_while_away(behaviour);
            wm.handle_command(Command::FocusWorkspace { index: 0 });
            wm.on_window_event(WindowEventKind::MinimizeEnd, Hwnd(1));
            wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));
            // Back from a minimize takes a restore that keeps the maximize; back from a hide takes none.
            let owed = if behaviour == HidingBehaviour::Minimize {
                2
            } else {
                1
            };
            assert!(
                restores_of(&platform, 1) >= owed,
                "{behaviour:?}: it came back maximized though it floats"
            );
            assert!(wm.is_floating(WindowId(1)), "{behaviour:?}");
        }
    }

    #[test]
    fn a_maximize_released_by_a_rule_while_put_away_stays_out_of_the_model_with_the_keyboard() {
        for behaviour in [HidingBehaviour::Minimize, HidingBehaviour::Hide] {
            for focus_first in [false, true] {
                let (mut wm, platform) = notes_floated_while_away(behaviour);
                if focus_first {
                    // A click on its taskbar button brings it back and gives it the keyboard.
                    change(&platform, 1, |w| {
                        w.minimized = false;
                        w.visible = true;
                    });
                    wm.on_window_event(WindowEventKind::MinimizeEnd, Hwnd(1));
                    wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
                } else {
                    wm.handle_command(Command::FocusWorkspace { index: 0 });
                    wm.on_window_event(WindowEventKind::MinimizeEnd, Hwnd(1));
                    wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
                }
                wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));
                let maximized = wm
                    .core
                    .workspace(0, 0)
                    .unwrap()
                    .maximized_window()
                    .map(|w| w.id);
                assert_eq!(
                    maximized, None,
                    "{behaviour:?}, focus first {focus_first}: the model took the maximize a rule released"
                );
                assert!(
                    wm.is_floating(WindowId(1)),
                    "{behaviour:?}, focus first {focus_first}"
                );
            }
        }
    }

    #[test]
    fn a_minimize_windows_refuses_leaves_the_window_in_the_layout() {
        let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Notes")]);
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
        platform
            .refused_shows
            .lock()
            .unwrap()
            .push((Hwnd(1), ShowState::Minimize));
        wm.handle_command(Command::Minimize);
        assert!(!platform.is_minimized(Hwnd(1)));
        assert!(
            wm.state().is_managed(WindowId(1)),
            "on screen, and its tile went to another"
        );
        assert!(
            !wm.minimized.contains(&Hwnd(1)),
            "a minimize of its own would read as Mochi's"
        );
    }

    #[test]
    fn a_maximize_windows_refuses_leaves_the_workspace_tiled() {
        let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Notes")]);
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
        platform
            .refused_shows
            .lock()
            .unwrap()
            .push((Hwnd(1), ShowState::Maximize));
        wm.handle_command(Command::ToggleMaximize);
        let maximized = wm
            .core
            .workspace(0, 0)
            .unwrap()
            .maximized_window()
            .map(|w| w.id);
        assert_eq!(
            maximized, None,
            "the model holds a maximize Windows refused"
        );
        assert!(
            !wm.we_hid(Hwnd(2)),
            "hidden behind a maximize that is not there"
        );
    }

    #[test]
    fn a_restore_windows_refuses_leaves_the_maximize_in_the_model() {
        let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Notes")]);
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
        wm.handle_command(Command::ToggleMaximize);
        platform.user_maximizes(Hwnd(1));
        for state in [ShowState::Restore, ShowState::RestoreNoActivate] {
            platform
                .refused_shows
                .lock()
                .unwrap()
                .push((Hwnd(1), state));
        }
        wm.handle_command(Command::ToggleMaximize);
        assert!(platform.is_maximized(Hwnd(1)));
        let maximized = wm
            .core
            .workspace(0, 0)
            .unwrap()
            .maximized_window()
            .map(|w| w.id);
        assert_eq!(
            maximized,
            Some(WindowId(1)),
            "the model gave up a maximize Windows kept"
        );
        assert!(
            wm.we_hid(Hwnd(2)),
            "the tile behind the maximized window came back on screen"
        );
        let cloaks = platform.cloaks.lock().unwrap();
        let last = cloaks.iter().rfind(|(w, _)| *w == Hwnd(2));
        assert_eq!(last, Some(&(Hwnd(2), true)));
    }

    #[test]
    fn a_maximize_released_behind_a_stack_is_undone_when_the_window_comes_back() {
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);
        wm.core.window_hiding_behaviour = HidingBehaviour::Minimize;
        wm.core.window_container_behaviour = mochi_core::model::WindowContainerBehaviour::Append;
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
        wm.handle_command(Command::ToggleMaximize);
        platform.windows.lock().unwrap().push(window(2, "Notes"));
        wm.on_window_event(WindowEventKind::Created, Hwnd(2));
        // Behind the new window in one stack, so off screen.
        assert!(platform.window_info(Hwnd(1)).unwrap().minimized);

        platform.shows.lock().unwrap().clear();
        wm.handle_command(Command::CycleStack {
            direction: mochi_client::CycleDirection::Next,
        });
        wm.on_window_event(WindowEventKind::MinimizeEnd, Hwnd(1));
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));
        let restores = platform
            .shows
            .lock()
            .unwrap()
            .iter()
            .filter(|(hwnd, state)| {
                *hwnd == Hwnd(1)
                    && matches!(state, ShowState::Restore | ShowState::RestoreNoActivate)
            })
            .count();
        // One brings it back from the minimize, which keeps a maximize; one takes it out of that.
        assert!(
            restores >= 2,
            "it came back maximized over its tile: {restores}"
        );
    }

    #[test]
    fn a_choice_by_hand_holds_over_a_reload() {
        let (mut wm, platform) = notes_floating_by_rule();
        wm.handle_command(Command::ToggleFloat);
        let config = std::env::temp_dir().join("mochi-wm-by-hand-config.json");
        std::fs::write(
            &config,
            r#"{ "floating_applications": [{ "kind": "Title", "id": "Notes", "matching_strategy": "Equals" }] }"#,
        )
        .unwrap();
        wm.session.config_path = config.clone();
        let reloaded = wm.reload_config();
        let _ = std::fs::remove_file(&config);
        reloaded.unwrap();
        assert!(!wm.is_floating(WindowId(1)), "the reload floated it");
        wm.on_window_event(WindowEventKind::NameChange, Hwnd(1));
        minimize_and_restore(&mut wm, &platform, 1);
        assert!(
            !wm.is_floating(WindowId(1)),
            "the rule read again floated it"
        );
    }

    #[test]
    fn a_new_window_does_not_inherit_a_choice_made_for_its_handle() {
        let (mut wm, platform) = manager(vec![window(1, "Calc"), window(2, "Editor")]);
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
        wm.handle_command(Command::ToggleFloat);
        platform
            .windows
            .lock()
            .unwrap()
            .retain(|w| w.hwnd != Hwnd(1));
        wm.on_window_event(WindowEventKind::Destroyed, Hwnd(1));
        platform.windows.lock().unwrap().push(window(1, "Another"));
        wm.on_window_event(WindowEventKind::Shown, Hwnd(1));
        assert!(wm.state().is_managed(WindowId(1)));
        assert!(!wm.is_floating(WindowId(1)));
    }

    #[test]
    fn a_toggle_that_changes_nothing_decides_nothing() {
        let (mut wm, platform) = notes_floating_by_rule();
        wm.handle_command(Command::TogglePause);
        wm.handle_command(Command::ToggleFloat);
        wm.handle_command(Command::TogglePause);
        assert!(wm.is_floating(WindowId(1)));
        minimize_and_restore(&mut wm, &platform, 1);
        assert!(wm.is_floating(WindowId(1)), "the rule no longer counts");
    }

    #[test]
    fn a_window_tiled_by_hand_that_comes_back_during_a_pause_is_tiled_after_it() {
        let (mut wm, platform) = notes_floating_by_rule();
        wm.handle_command(Command::ToggleFloat);
        change(&platform, 1, |w| w.minimized = true);
        wm.on_window_event(WindowEventKind::MinimizeStart, Hwnd(1));
        wm.handle_command(Command::TogglePause);
        change(&platform, 1, |w| w.minimized = false);
        wm.on_window_event(WindowEventKind::MinimizeEnd, Hwnd(1));
        wm.handle_command(Command::TogglePause);
        assert!(wm.state().is_managed(WindowId(1)));
        assert!(!wm.is_floating(WindowId(1)));
    }

    #[test]
    fn a_game_the_user_tiled_by_hand_stays_tiled_after_a_minimize() {
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);
        platform.windows.lock().unwrap().push(window(2, "Game"));
        goes_fullscreen(&platform, Hwnd(2), main_screen().size);
        wm.on_window_event(WindowEventKind::Created, Hwnd(2));
        give_back_after_fullscreen(&mut wm, &platform, Hwnd(2));
        assert!(wm.is_floating(WindowId(2)));

        assert!(wm.core.focus_window(WindowId(2)).is_ok());
        assert!(wm.handle_command(Command::ToggleFloat).0.is_ok());
        assert!(!wm.is_floating(WindowId(2)), "the toggle did not tile it");

        wm.on_window_event(WindowEventKind::MinimizeStart, Hwnd(2));
        wm.on_window_event(WindowEventKind::MinimizeEnd, Hwnd(2));
        assert!(wm.state().is_managed(WindowId(2)), "it came back");
        assert!(
            !wm.is_floating(WindowId(2)),
            "the game floated again after the user had tiled it"
        );
    }

    #[test]
    fn a_scratchpad_the_user_started_takes_the_keyboard_over_a_fullscreen_window() {
        let (mut wm, platform) = scratch_manager(vec![process_window(1, "Game", 10)]);
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));
        assert!(wm.fullscreen.contains_key(&Hwnd(1)));

        assert_eq!(toggle(&mut wm), Response::Ok);
        platform
            .windows
            .lock()
            .unwrap()
            .push(process_window(5, "scratch", 50));
        platform.focused.lock().unwrap().clear();
        wm.on_window_event(WindowEventKind::Created, Hwnd(5));

        assert_eq!(
            platform.focused.lock().unwrap().last(),
            Some(&Hwnd(5)),
            "the scratchpad the user asked for opened without the keyboard"
        );
    }

    #[test]
    fn focus_follows_mouse_still_moves_the_focus_past_a_fullscreen_window() {
        let (mut wm, platform) = two_screens();
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
        wm.core.focus_follows_mouse =
            Some(mochi_core::model::FocusFollowsMouseImplementation::Mochi);
        platform.focused.lock().unwrap().clear();

        wm.on_mouse_focus(Hwnd(3));

        assert_eq!(
            *platform.focused.lock().unwrap(),
            vec![Hwnd(3)],
            "the mouse the user moved was held back by the fullscreen window"
        );
    }

    #[test]
    fn with_fullscreen_passthrough_off_a_new_window_takes_the_focus() {
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);
        wm.core.fullscreen_passthrough = false;
        platform
            .windows
            .lock()
            .unwrap()
            .insert(0, window(9, "Game"));
        goes_fullscreen(&platform, Hwnd(9), main_screen().size);

        platform.windows.lock().unwrap().push(window(3, "Chat"));
        platform.focused.lock().unwrap().clear();
        wm.on_window_event(WindowEventKind::Created, Hwnd(3));

        assert!(
            platform.focused.lock().unwrap().contains(&Hwnd(3)),
            "the focus was held although fullscreen windows are not left alone"
        );
    }

    #[test]
    fn an_unmanaged_window_a_rule_keeps_tiled_does_not_hold_the_focus() {
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);
        wm.core
            .rules
            .fullscreen_passthrough_ignore_rules
            .push(titled("Player"));
        platform
            .windows
            .lock()
            .unwrap()
            .insert(0, window(9, "Player"));
        goes_fullscreen(&platform, Hwnd(9), main_screen().size);

        platform.windows.lock().unwrap().push(window(3, "Chat"));
        platform.focused.lock().unwrap().clear();
        wm.on_window_event(WindowEventKind::Created, Hwnd(3));

        assert!(
            platform.focused.lock().unwrap().contains(&Hwnd(3)),
            "a window the rules keep tiled held the focus like a fullscreen game"
        );
    }

    #[test]
    fn a_game_that_goes_fullscreen_during_a_pause_floats_after_it() {
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);
        platform.windows.lock().unwrap().push(window(2, "Game"));
        wm.on_window_event(WindowEventKind::Created, Hwnd(2));
        assert!(wm.state().is_managed(WindowId(2)));

        // Game mode starts before the game has taken the screen.
        wm.handle_command(Command::TogglePause);
        goes_fullscreen(&platform, Hwnd(2), main_screen().size);
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(2));
        wm.handle_command(Command::TogglePause);
        assert!(!wm.state().is_paused);

        // It drops out of fullscreen for a moment as it sets the display mode.
        leaves_fullscreen(&platform, Hwnd(2));
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(2));
        goes_fullscreen(&platform, Hwnd(2), main_screen().size);
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(2));

        give_back_after_fullscreen(&mut wm, &platform, Hwnd(2));
        assert_eq!(
            platform.rect_of(Hwnd(2)),
            None,
            "a game that went fullscreen during a pause was pulled into a tile"
        );
    }

    #[test]
    fn a_reload_that_leaves_game_mode_does_not_take_the_focus_off_the_game() {
        let (mut wm, platform) = manager(vec![window(1, "Game"), window(2, "Editor")]);
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
        assert!(wm.fullscreen.contains_key(&Hwnd(1)));

        // Game mode, entered with every key bound and tiling running. Set up
        // by hand so that no keyboard hook is installed.
        wm.before_game_mode = Some((Gate::All, false));
        wm.handle_command(Command::TogglePause);

        // A chat opens behind the game while tiling is paused.
        platform.windows.lock().unwrap().push(window(3, "Chat"));
        wm.on_window_event(WindowEventKind::Created, Hwnd(3));
        platform.focused.lock().unwrap().clear();

        // What a reloaded hotkey file without the toggle does.
        assert!(
            wm.leave_game_mode("the reloaded file cannot toggle it")
                .is_ok()
        );
        assert!(!wm.state().is_paused);
        assert!(wm.state().is_managed(WindowId(3)), "the chat was picked up");
        assert!(
            platform.focused.lock().unwrap().is_empty(),
            "a reload moved the focus off the game: {:?}",
            platform.focused.lock().unwrap()
        );
        assert_eq!(platform.desktop_focus.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_monocle_window_mochi_put_over_the_monitor_is_not_fullscreen() {
        // An auto-hidden taskbar and no padding: the monocle tile IS the
        // monitor, and a captionless window placed there is where Mochi put it.
        let screen = MonitorInfo {
            work_area: main_screen().size,
            ..main_screen()
        };
        let (mut wm, platform) = manager_on(vec![window(1, "Terminal")], vec![screen]);
        wm.core.default_workspace_padding = 0;
        wm.core.default_container_padding = 0;
        wm.handle_command(Command::ToggleMonocle);
        let placed = platform
            .rect_of(Hwnd(1))
            .expect("monocle placed the window");
        assert_eq!(placed, main_screen().size);

        goes_fullscreen(&platform, Hwnd(1), placed);
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));
        assert!(
            wm.fullscreen.is_empty(),
            "Mochi's own monocle rect was taken for a fullscreen window"
        );
        platform.clear_history();
        wm.handle_command(Command::Retile);
        assert_eq!(platform.rect_of(Hwnd(1)), Some(placed));
    }

    #[test]
    fn a_fullscreen_passthrough_ignore_rule_keeps_the_window_tiled() {
        let (mut wm, platform) = two_screens();
        wm.core
            .rules
            .fullscreen_passthrough_ignore_rules
            .push(titled("Game"));
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));
        assert!(wm.fullscreen.is_empty());

        platform.clear_history();
        wm.handle_command(Command::Retile);
        assert_eq!(
            platform.rect_of(Hwnd(1)),
            wm.state().rect_for_window(WindowId(1))
        );
    }

    #[test]
    fn a_minimized_fullscreen_window_gives_its_monitor_back() {
        let (mut wm, platform) = two_screens();
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));
        assert!(!wm.fullscreen.is_empty());

        wm.on_window_event(WindowEventKind::MinimizeStart, Hwnd(1));
        assert!(wm.fullscreen.is_empty(), "the hold outlived the window");
        platform.clear_history();
        wm.handle_command(Command::Retile);
        assert_eq!(
            platform.rect_of(Hwnd(2)),
            wm.state().rect_for_window(WindowId(2)),
            "the monitor stayed frozen after its fullscreen window was minimized"
        );
    }

    #[test]
    fn turning_passthrough_off_gives_the_monitor_back() {
        let (mut wm, platform) = two_screens();
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));
        assert!(!wm.fullscreen.is_empty());

        // What a reload that sets `fullscreen_passthrough` to false does.
        wm.core.fullscreen_passthrough = false;
        wm.recheck_fullscreen("the configuration changed");
        assert!(wm.fullscreen.is_empty(), "the monitor stayed held");
        platform.clear_history();
        wm.handle_command(Command::Retile);
        assert_eq!(
            platform.rect_of(Hwnd(1)),
            wm.state().rect_for_window(WindowId(1))
        );
    }

    fn sends(wm: &mut WindowManager, kind: WindowEventKind, hwnd: isize) {
        wm.on_event(Event::Window {
            kind,
            hwnd: Hwnd(hwnd),
        });
    }

    fn alters(platform: &FakePlatform, hwnd: isize, f: impl Fn(&mut WindowInfo)) {
        f(platform
            .windows
            .lock()
            .unwrap()
            .iter_mut()
            .find(|w| w.hwnd == Hwnd(hwnd))
            .unwrap());
    }

    /// A "save as" box over window 1: owned, so never tiled.
    fn save_box() -> WindowInfo {
        let mut d = window(50, "Save as");
        d.owner = Some(Hwnd(1));
        d
    }

    #[test]
    fn a_window_closing_elsewhere_leaves_the_keyboard_in_the_dialog() {
        let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Build")]);
        platform.windows.lock().unwrap().insert(0, save_box());
        sends(&mut wm, WindowEventKind::Foreground, 50);
        assert!(
            !wm.core.is_managed(window_id(Hwnd(50))),
            "the dialog is not tiled"
        );
        platform.focused.lock().unwrap().clear();
        platform
            .windows
            .lock()
            .unwrap()
            .retain(|w| w.hwnd != Hwnd(2));
        sends(&mut wm, WindowEventKind::Destroyed, 2);
        assert_eq!(
            platform.focused.lock().unwrap().as_slice(),
            &[] as &[Hwnd],
            "keyboard taken from the dialog"
        );
    }

    #[test]
    fn a_window_minimizing_elsewhere_leaves_the_keyboard_in_the_dialog() {
        let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Build")]);
        platform.windows.lock().unwrap().insert(0, save_box());
        sends(&mut wm, WindowEventKind::Foreground, 50);
        platform.focused.lock().unwrap().clear();
        alters(&platform, 2, |w| w.minimized = true);
        sends(&mut wm, WindowEventKind::MinimizeStart, 2);
        assert_eq!(
            platform.focused.lock().unwrap().as_slice(),
            &[] as &[Hwnd],
            "keyboard taken from the dialog"
        );
    }

    #[test]
    fn a_window_that_opens_behind_leaves_the_keyboard_in_the_dialog() {
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);
        platform.windows.lock().unwrap().insert(0, save_box());
        sends(&mut wm, WindowEventKind::Foreground, 50);
        platform.focused.lock().unwrap().clear();
        platform.windows.lock().unwrap().push(window(3, "Updater"));
        sends(&mut wm, WindowEventKind::Shown, 3);
        assert_eq!(
            platform.focused.lock().unwrap().as_slice(),
            &[] as &[Hwnd],
            "keyboard taken from the dialog"
        );
    }

    #[test]
    fn closing_a_window_beside_the_focused_tile_moves_nothing() {
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Editor"), window(2, "Build")], Hwnd(1));
        platform.focused.lock().unwrap().clear();
        platform
            .windows
            .lock()
            .unwrap()
            .retain(|w| w.hwnd != Hwnd(2));
        sends(&mut wm, WindowEventKind::Destroyed, 2);
        assert!(platform.focused.lock().unwrap().is_empty());
    }

    #[test]
    fn closing_the_focused_tile_hands_the_keyboard_on() {
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Editor"), window(2, "Build")], Hwnd(2));
        platform.focused.lock().unwrap().clear();
        platform
            .windows
            .lock()
            .unwrap()
            .retain(|w| w.hwnd != Hwnd(2));
        sends(&mut wm, WindowEventKind::Destroyed, 2);
        assert_eq!(platform.focused.lock().unwrap().as_slice(), &[Hwnd(1)]);
    }

    #[test]
    fn a_window_opening_from_the_desktop_gets_the_keyboard() {
        let mut desk = window(60, "Program Manager");
        desk.class = "Progman".into();
        desk.exe = "explorer.exe".into();
        let (mut wm, platform) = manager(vec![desk]);
        sends(&mut wm, WindowEventKind::Foreground, 60);
        platform.focused.lock().unwrap().clear();
        platform.windows.lock().unwrap().push(window(3, "New"));
        sends(&mut wm, WindowEventKind::Shown, 3);
        assert_eq!(platform.focused.lock().unwrap().as_slice(), &[Hwnd(3)]);
    }

    #[test]
    fn a_key_still_takes_the_keyboard_from_a_dialog() {
        let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Build")]);
        platform.windows.lock().unwrap().insert(0, save_box());
        sends(&mut wm, WindowEventKind::Foreground, 50);
        platform.focused.lock().unwrap().clear();
        wm.handle_command(Command::CycleFocus {
            direction: mochi_client::CycleDirection::Next,
        });
        assert_eq!(platform.focused.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_tile_closing_leaves_the_keyboard_in_the_scratchpad() {
        let (mut wm, platform) = scratch_manager(vec![
            process_window(9, "scratch", 77),
            window(1, "Editor"),
            window(2, "Build"),
        ]);
        toggle(&mut wm);
        let held = wm.scratchpads[0].hwnd.expect("the pad holds a window");
        wm.foreground = Some(held);
        platform.focused.lock().unwrap().clear();
        platform
            .windows
            .lock()
            .unwrap()
            .retain(|w| w.hwnd != Hwnd(2));
        sends(&mut wm, WindowEventKind::Destroyed, 2);
        assert_eq!(
            platform.focused.lock().unwrap().as_slice(),
            &[] as &[Hwnd],
            "keyboard taken from the scratchpad"
        );
    }

    #[test]
    fn a_window_closing_elsewhere_leaves_the_pointer_in_the_dialog() {
        let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Build")]);
        wm.core.mouse_follows_focus = true;
        platform.windows.lock().unwrap().insert(0, save_box());
        sends(&mut wm, WindowEventKind::Foreground, 50);
        platform.points_at(-7, -7);
        platform
            .windows
            .lock()
            .unwrap()
            .retain(|w| w.hwnd != Hwnd(2));
        sends(&mut wm, WindowEventKind::Destroyed, 2);
        assert_eq!(
            *platform.cursor.lock().unwrap(),
            (-7, -7),
            "the pointer was pulled out of the dialog"
        );
    }

    #[test]
    fn the_pointer_still_follows_when_the_focused_tile_closes() {
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Editor"), window(2, "Build")], Hwnd(2));
        wm.core.mouse_follows_focus = true;
        platform.points_at(-7, -7);
        platform
            .windows
            .lock()
            .unwrap()
            .retain(|w| w.hwnd != Hwnd(2));
        sends(&mut wm, WindowEventKind::Destroyed, 2);
        assert_ne!(*platform.cursor.lock().unwrap(), (-7, -7));
    }

    #[test]
    fn an_ignored_program_keeps_the_keyboard() {
        let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Build")]);
        wm.push_rule(RuleDecision::Ignore, titled("Calc"));
        platform
            .windows
            .lock()
            .unwrap()
            .insert(0, window(50, "Calc"));
        sends(&mut wm, WindowEventKind::Foreground, 50);
        platform.focused.lock().unwrap().clear();
        platform
            .windows
            .lock()
            .unwrap()
            .retain(|w| w.hwnd != Hwnd(2));
        sends(&mut wm, WindowEventKind::Destroyed, 2);
        assert!(
            platform.focused.lock().unwrap().is_empty(),
            "keyboard taken from an ignored program"
        );
    }

    #[test]
    fn the_pointer_stays_in_a_dialog_with_focus_follows_mouse() {
        let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Build")]);
        wm.core.mouse_follows_focus = true;
        wm.core.focus_follows_mouse =
            Some(mochi_core::model::FocusFollowsMouseImplementation::Mochi);
        platform.windows.lock().unwrap().insert(0, save_box());
        sends(&mut wm, WindowEventKind::Foreground, 50);
        platform.points_at(-7, -7);
        platform
            .windows
            .lock()
            .unwrap()
            .retain(|w| w.hwnd != Hwnd(2));
        sends(&mut wm, WindowEventKind::Destroyed, 2);
        assert_eq!(*platform.cursor.lock().unwrap(), (-7, -7));
    }

    #[test]
    fn an_elevated_window_keeps_the_keyboard() {
        let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Build")]);
        let mut elevated = window(50, "Installer");
        elevated.reachable = false;
        platform.windows.lock().unwrap().insert(0, elevated);
        sends(&mut wm, WindowEventKind::Foreground, 50);
        platform.focused.lock().unwrap().clear();
        platform
            .windows
            .lock()
            .unwrap()
            .retain(|w| w.hwnd != Hwnd(2));
        sends(&mut wm, WindowEventKind::Destroyed, 2);
        assert!(platform.focused.lock().unwrap().is_empty());
    }

    #[test]
    fn the_keyboard_moves_again_once_the_dialog_is_gone() {
        let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Build")]);
        platform.windows.lock().unwrap().insert(0, save_box());
        sends(&mut wm, WindowEventKind::Foreground, 50);
        // The dialog dies without an event.
        platform
            .windows
            .lock()
            .unwrap()
            .retain(|w| w.hwnd != Hwnd(50));
        platform.focused.lock().unwrap().clear();
        platform.windows.lock().unwrap().push(window(3, "New"));
        sends(&mut wm, WindowEventKind::Shown, 3);
        assert_eq!(platform.focused.lock().unwrap().as_slice(), &[Hwnd(3)]);
    }
    #[test]
    fn a_fullscreen_window_in_front_keeps_the_pointer() {
        let (mut wm, platform) = two_screens();
        wm.core.mouse_follows_focus = true;
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));
        platform.points_at(-7, -7);
        platform.windows.lock().unwrap().push(window(9, "Updater"));
        sends(&mut wm, WindowEventKind::Shown, 9);
        assert_eq!(*platform.cursor.lock().unwrap(), (-7, -7));
    }

    /// Player and Editor on the main screen, the player focused; Mail on the other.
    fn player_editor_and_mail() -> (WindowManager, Arc<FakePlatform>) {
        let mut mail = window(3, "Mail");
        mail.monitor = Some(MonitorId(2));
        manager_on_focused_on(
            vec![window(1, "Player"), window(2, "Editor"), mail],
            vec![main_screen(), portrait_screen()],
            Hwnd(1),
        )
    }

    fn goes_over(platform: &FakePlatform, hwnd: isize) {
        platform.moves_by_itself(Hwnd(hwnd), Rect::new(3900, 100, 4700, 700));
        alters(platform, hwnd, |w| w.monitor = Some(MonitorId(2)));
    }

    fn comes_back(platform: &FakePlatform, hwnd: isize) {
        platform.moves_by_itself(Hwnd(hwnd), Rect::new(100, 100, 900, 700));
        alters(platform, hwnd, |w| w.monitor = Some(MonitorId(1)));
    }

    fn screen_of(wm: &WindowManager, hwnd: isize) -> Option<usize> {
        wm.core.locate_window(WindowId(hwnd)).map(|at| at.0)
    }

    #[test]
    fn a_floating_window_dragged_to_the_other_screen_stays_there() {
        let (mut wm, platform) = player_editor_and_mail();
        assert!(wm.handle_command(Command::ToggleFloat).0.is_ok());
        assert!(wm.is_floating(WindowId(1)), "it floats");
        sends(&mut wm, WindowEventKind::MoveSizeStart, 1);
        platform.points_at(4000, 300);
        goes_over(&platform, 1);
        sends(&mut wm, WindowEventKind::MoveSizeEnd, 1);
        sends(&mut wm, WindowEventKind::Foreground, 2);
        platform.cloaks.lock().unwrap().clear();
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        let gone = platform.cloaks.lock().unwrap().contains(&(Hwnd(1), true));
        assert!(
            !gone,
            "a workspace switch on the main screen hid the window on the other screen"
        );
    }

    #[test]
    fn keys_act_on_the_screen_the_dragged_floating_window_is_on() {
        let (mut wm, platform) = player_editor_and_mail();
        wm.handle_command(Command::ToggleFloat);
        platform.points_at(4000, 300);
        goes_over(&platform, 1);
        sends(&mut wm, WindowEventKind::MoveSizeEnd, 1);
        sends(&mut wm, WindowEventKind::Foreground, 3);
        sends(&mut wm, WindowEventKind::Foreground, 1);
        assert_eq!(
            wm.state().focused_monitor_idx(),
            1,
            "the keys go to the other screen"
        );
    }

    #[test]
    fn a_floating_window_dragged_on_its_own_screen_leaves_with_its_workspace() {
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Player"), window(2, "Editor")], Hwnd(1));
        wm.handle_command(Command::ToggleFloat);
        platform.moves_by_itself(Hwnd(1), Rect::new(900, 100, 1700, 700));
        sends(&mut wm, WindowEventKind::MoveSizeEnd, 1);
        platform.cloaks.lock().unwrap().clear();
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        assert!(platform.cloaks.lock().unwrap().contains(&(Hwnd(1), true)));
    }

    #[test]
    fn a_floating_window_sent_over_by_windows_belongs_to_that_screen() {
        let (mut wm, platform) = player_editor_and_mail();
        wm.handle_command(Command::ToggleFloat);
        goes_over(&platform, 1);
        sends(&mut wm, WindowEventKind::LocationChange, 1);
        assert_eq!(
            wm.core.locate_window(window_id(Hwnd(1))).map(|x| x.0),
            Some(1),
            "still filed under the first screen"
        );
    }

    #[test]
    fn the_keys_follow_the_dropped_window_at_once() {
        let (mut wm, platform) = player_editor_and_mail();
        wm.handle_command(Command::ToggleFloat);
        sends(&mut wm, WindowEventKind::MoveSizeStart, 1);
        platform.points_at(4000, 300);
        goes_over(&platform, 1);
        platform.focused.lock().unwrap().clear();
        sends(&mut wm, WindowEventKind::MoveSizeEnd, 1);
        assert_eq!(
            wm.state().focused_monitor_idx(),
            1,
            "the keys stay on the first screen"
        );
        assert!(platform.focused.lock().unwrap().is_empty());
    }

    #[test]
    fn a_floating_window_sent_over_without_the_keyboard_leaves_the_focus_alone() {
        let (mut wm, platform) = player_editor_and_mail();
        wm.handle_command(Command::ToggleFloat);
        // The first window of the list is the one in front.
        platform.windows.lock().unwrap().swap(0, 1);
        sends(&mut wm, WindowEventKind::Foreground, 2);
        goes_over(&platform, 1);
        sends(&mut wm, WindowEventKind::LocationChange, 1);
        assert_eq!(screen_of(&wm, 1), Some(1));
        assert_eq!(wm.state().focused_window_id(), Some(WindowId(2)));
        assert_eq!(
            wm.state().workspace(1, 0).unwrap().focused_window_id(),
            Some(WindowId(3)),
            "the other screen forgot its own focused window"
        );
    }

    #[test]
    fn a_floating_window_dragged_there_and_back_is_home_again() {
        let (mut wm, platform) = player_editor_and_mail();
        wm.handle_command(Command::ToggleFloat);
        goes_over(&platform, 1);
        sends(&mut wm, WindowEventKind::MoveSizeEnd, 1);
        assert_eq!(screen_of(&wm, 1), Some(1));
        comes_back(&platform, 1);
        sends(&mut wm, WindowEventKind::MoveSizeEnd, 1);
        assert_eq!(screen_of(&wm, 1), Some(0));
        assert!(wm.is_floating(WindowId(1)));
        assert_eq!(wm.state().focused_monitor_idx(), 0);
    }

    #[test]
    fn a_floating_window_is_not_refiled_in_the_middle_of_a_drag() {
        let (mut wm, platform) = player_editor_and_mail();
        wm.handle_command(Command::ToggleFloat);
        sends(&mut wm, WindowEventKind::MoveSizeStart, 1);
        goes_over(&platform, 1);
        sends(&mut wm, WindowEventKind::LocationChange, 1);
        assert_eq!(screen_of(&wm, 1), Some(0));
    }

    #[test]
    fn a_paused_or_minimized_floating_window_is_not_refiled() {
        let (mut wm, platform) = player_editor_and_mail();
        wm.handle_command(Command::ToggleFloat);
        goes_over(&platform, 1);
        wm.core.is_paused = true;
        sends(&mut wm, WindowEventKind::MoveSizeEnd, 1);
        sends(&mut wm, WindowEventKind::LocationChange, 1);
        assert_eq!(screen_of(&wm, 1), Some(0), "refiled while paused");
        wm.core.is_paused = false;
        alters(&platform, 1, |w| w.minimized = true);
        sends(&mut wm, WindowEventKind::LocationChange, 1);
        assert_eq!(screen_of(&wm, 1), Some(0), "refiled while minimized");
    }

    #[test]
    fn a_floating_window_dropped_on_a_monocle_floats_over_it() {
        let (mut wm, platform) = player_editor_and_mail();
        wm.handle_command(Command::ToggleFloat);
        sends(&mut wm, WindowEventKind::Foreground, 3);
        wm.handle_command(Command::ToggleMonocle);
        sends(&mut wm, WindowEventKind::Foreground, 1);
        goes_over(&platform, 1);
        let placed = platform.last_placements();
        sends(&mut wm, WindowEventKind::MoveSizeEnd, 1);
        let target = wm.state().workspace(1, 0).unwrap();
        assert!(target.is_monocle(), "the drop ended the monocle");
        assert_eq!(
            wm.state().focused_window_id(),
            Some(WindowId(1)),
            "the keys act on the window under it"
        );
        assert!(target.visible_window_ids().contains(&WindowId(1)));
        assert_eq!(
            platform.last_placements(),
            placed,
            "a layout ran for a drop"
        );
    }

    #[test]
    fn a_floating_window_of_an_unplugged_screen_is_kept() {
        let (mut wm, platform) = player_editor_and_mail();
        wm.handle_command(Command::ToggleFloat);
        goes_over(&platform, 1);
        sends(&mut wm, WindowEventKind::MoveSizeEnd, 1);
        platform.set_monitors(vec![main_screen()]);
        comes_back(&platform, 1);
        sends(&mut wm, WindowEventKind::LocationChange, 1);
        wm.refresh_monitors();
        assert_eq!(screen_of(&wm, 1), Some(0));
        assert!(wm.is_floating(WindowId(1)));
    }

    /// The player floats on screen 0 and holds the keyboard.
    fn player_floats() -> (WindowManager, Arc<FakePlatform>) {
        let (mut wm, platform) = player_editor_and_mail();
        assert!(wm.handle_command(Command::ToggleFloat).0.is_ok());
        assert!(wm.is_floating(WindowId(1)));
        (wm, platform)
    }

    #[test]
    fn a_new_title_does_not_pull_a_dragged_window_back() {
        let (mut wm, platform) = player_floats();
        let by_exe = |id: &str| {
            MatchingRule::Simple(mochi_core::rules::IdWithIdentifier {
                kind: ApplicationIdentifier::Exe,
                id: id.into(),
                matching_strategy: Some(MatchingStrategy::Equals),
            })
        };
        let exe = window(1, "Player").exe;
        wm.core
            .rules
            .object_name_change_applications
            .push(by_exe(&exe));
        wm.workspace_rules.push(WorkspaceRule {
            monitor: 0,
            workspace: 0,
            rule: by_exe(&exe),
            initial_only: false,
        });
        goes_over(&platform, 1);
        sends(&mut wm, WindowEventKind::MoveSizeEnd, 1);
        assert_eq!(screen_of(&wm, 1), Some(1));
        alters(&platform, 1, |w| w.title = "Player, next song".into());
        sends(&mut wm, WindowEventKind::NameChange, 1);
        assert_eq!(screen_of(&wm, 1), Some(1), "the title pulled it back");
        assert!(wm.is_floating(WindowId(1)), "the title tiled it");
    }

    #[test]
    fn a_floating_game_that_changes_its_screen_belongs_to_the_new_one() {
        let (mut wm, platform) = player_floats();
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        sends(&mut wm, WindowEventKind::LocationChange, 1);
        assert_eq!(wm.fullscreen.get(&Hwnd(1)), Some(&0));
        goes_fullscreen(&platform, Hwnd(1), portrait_screen().size);
        alters(&platform, 1, |w| w.monitor = Some(MonitorId(2)));
        sends(&mut wm, WindowEventKind::LocationChange, 1);
        assert_eq!(wm.fullscreen.get(&Hwnd(1)), Some(&1));
        assert_eq!(screen_of(&wm, 1), Some(1));
    }

    #[test]
    fn a_floating_window_dropped_as_maximized_belongs_to_the_other_screen() {
        let (mut wm, platform) = player_floats();
        sends(&mut wm, WindowEventKind::MoveSizeStart, 1);
        goes_over(&platform, 1);
        platform.user_maximizes(Hwnd(1));
        // Windows maximizes it on release, and a move is still in the queue.
        sends(&mut wm, WindowEventKind::LocationChange, 1);
        sends(&mut wm, WindowEventKind::MoveSizeEnd, 1);
        assert_eq!(screen_of(&wm, 1), Some(1));
        let there = wm.state().workspace(1, 0).unwrap();
        assert_eq!(there.maximized_window().map(|w| w.id), Some(WindowId(1)));
        assert!(!wm.state().workspace(0, 0).unwrap().is_maximized());
    }

    #[test]
    fn a_window_sent_to_an_empty_screen_can_be_reached_by_key() {
        let (mut wm, platform) = player_floats();
        platform
            .windows
            .lock()
            .unwrap()
            .retain(|w| w.hwnd != Hwnd(3));
        sends(&mut wm, WindowEventKind::Destroyed, 3);
        sends(&mut wm, WindowEventKind::Foreground, 2);
        platform.windows.lock().unwrap().rotate_left(1);
        goes_over(&platform, 1);
        sends(&mut wm, WindowEventKind::LocationChange, 1);
        assert_eq!(screen_of(&wm, 1), Some(1));
        assert_eq!(wm.state().focused_monitor_idx(), 0, "the focus went along");
        wm.handle_command(Command::FocusMonitor { index: 1 });
        assert_eq!(wm.state().focused_window_id(), Some(WindowId(1)));
    }

    #[test]
    fn a_window_dragged_during_a_pause_belongs_to_its_screen_after_it() {
        let (mut wm, platform) = player_floats();
        wm.handle_command(Command::TogglePause);
        goes_over(&platform, 1);
        sends(&mut wm, WindowEventKind::MoveSizeEnd, 1);
        assert_eq!(screen_of(&wm, 1), Some(0), "nothing moves in a pause");
        wm.handle_command(Command::TogglePause);
        assert_eq!(screen_of(&wm, 1), Some(1));
    }

    #[test]
    fn a_window_across_both_screens_belongs_where_windows_says() {
        let (mut wm, platform) = player_floats();
        platform.moves_by_itself(Hwnd(1), Rect::new(3700, 100, 4500, 700));
        sends(&mut wm, WindowEventKind::MoveSizeEnd, 1);
        assert_eq!(screen_of(&wm, 1), Some(0));
        alters(&platform, 1, |w| w.monitor = Some(MonitorId(2)));
        sends(&mut wm, WindowEventKind::MoveSizeEnd, 1);
        assert_eq!(screen_of(&wm, 1), Some(1));
    }

    #[test]
    fn a_window_mochi_is_moving_is_not_refiled_on_the_way() {
        let (mut wm, platform) = player_floats();
        let on = r#"{ "animation": { "enabled": true, "duration": 60000 } }"#;
        wm.visuals.set_settings(&serde_json::from_str(on).unwrap());
        let rect = Rect::new(3900, 100, 4700, 700);
        wm.visuals.apply_layout(&[(Hwnd(1), rect)]);
        assert!(wm.visuals.is_moving(Hwnd(1)));
        alters(&platform, 1, |w| w.monitor = Some(MonitorId(2)));
        sends(&mut wm, WindowEventKind::LocationChange, 1);
        assert_eq!(screen_of(&wm, 1), Some(0));
    }

    #[test]
    fn the_pointer_stays_in_a_dialog_nobody_has_heard_of_yet() {
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Editor"), window(2, "Build")], Hwnd(1));
        wm.core.mouse_follows_focus = true;
        sends(&mut wm, WindowEventKind::Foreground, 1);
        platform.points_at(-7, -7);
        // The dialog is in front, the event that says so still in the queue.
        let mut windows = platform.windows.lock().unwrap();
        windows.retain(|w| w.hwnd != Hwnd(2));
        windows.insert(0, save_box());
        drop(windows);
        sends(&mut wm, WindowEventKind::Destroyed, 2);
        assert_eq!(*platform.cursor.lock().unwrap(), (-7, -7));
    }

    #[test]
    fn an_overlay_nobody_can_type_in_does_not_keep_the_keyboard() {
        for ex_style in [
            crate::platform::types::ex_style::WS_EX_NOACTIVATE,
            crate::platform::types::ex_style::WS_EX_TRANSPARENT,
        ] {
            let (mut wm, platform) = manager(vec![window(1, "Editor"), window(2, "Build")]);
            sends(&mut wm, WindowEventKind::Foreground, 2);
            let mut overlay = window(60, "Overlay");
            overlay.ex_style |= ex_style;
            let mut windows = platform.windows.lock().unwrap();
            windows.retain(|w| w.hwnd != Hwnd(2));
            windows.insert(0, overlay);
            drop(windows);
            platform.focused.lock().unwrap().clear();
            sends(&mut wm, WindowEventKind::Destroyed, 2);
            assert_eq!(platform.focused.lock().unwrap().as_slice(), &[Hwnd(1)]);
        }
    }

    #[test]
    fn a_frozen_scratchpad_does_not_hold_up_its_key() {
        let (mut wm, platform) = frozen_scratchpad(HidingBehaviour::Cloak);
        platform.thaw();
        toggle(&mut wm);
        alters(&platform, 5, |w| w.minimized = true);
        platform.freeze(Hwnd(5));
        toggle(&mut wm);
        assert_eq!(waited(&platform), []);
    }

    #[test]
    fn a_scratchpad_that_came_back_late_is_dismissed_by_the_next_key() {
        for behaviour in [HidingBehaviour::Hide, HidingBehaviour::Minimize] {
            let (mut wm, platform) = frozen_scratchpad(behaviour);
            toggle(&mut wm);
            assert!(wm.we_hid(Hwnd(5)), "nobody has seen it come back yet");
            platform.thaw();
            alters(&platform, 5, |w| {
                w.visible = true;
                w.minimized = false;
            });
            for _ in 0..2 {
                sends(&mut wm, WindowEventKind::Shown, 5);
                sends(&mut wm, WindowEventKind::Foreground, 1);
            }
            assert!(!wm.we_hid(Hwnd(5)), "{behaviour:?}: still in the record");
        }
    }

    /// The scratchpad window 5 is off screen and its program frozen.
    fn frozen_scratchpad(behaviour: HidingBehaviour) -> (WindowManager, Arc<FakePlatform>) {
        let (mut wm, platform) = scratch_manager(vec![process_window(1, "Editor", 10)]);
        wm.core.window_hiding_behaviour = behaviour;
        assert_eq!(toggle(&mut wm), Response::Ok);
        platform
            .windows
            .lock()
            .unwrap()
            .push(process_window(5, "scratch", 50));
        sends(&mut wm, WindowEventKind::Created, 5);
        assert_eq!(toggle(&mut wm), Response::Ok);
        assert!(wm.we_hid(Hwnd(5)));
        alters(&platform, 5, |w| {
            w.visible = behaviour != HidingBehaviour::Hide
        });
        platform.freeze(Hwnd(5));
        (wm, platform)
    }

    #[test]
    fn a_window_whose_hide_has_not_run_yet_stays_in_the_record() {
        let (mut wm, platform) = one_of_three_freezes();
        wm.core.window_hiding_behaviour = HidingBehaviour::Hide;
        // Both calls wait in the queue of the frozen program, so it still shows.
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        alters(&platform, 3, |w| w.visible = true);
        wm.handle_command(Command::FocusWorkspace { index: 0 });
        sends(&mut wm, WindowEventKind::Foreground, 2);
        assert!(wm.we_hid(Hwnd(3)), "the hide is still to come");
        platform.thaw();
        alters(&platform, 3, |w| w.visible = false);
        sends(&mut wm, WindowEventKind::Foreground, 1);
        assert!(wm.core.is_managed(WindowId(3)), "it lost its place");
    }

    #[test]
    fn a_window_that_never_left_the_screen_is_not_restored_at_the_next_start() {
        let platform = FakePlatform::new(vec![window(1, "Maximized"), window(2, "Shown")]);
        let path = std::env::temp_dir().join(format!("mochi-never-{}.json", std::process::id()));
        let mut hidden = Hidden::with_record(path.clone());
        hidden.hide(Hwnd(1), HidingBehaviour::Minimize);
        hidden.hide(Hwnd(2), HidingBehaviour::Hide);
        let recovered = crate::recover::recover(&platform, &path);
        assert!(recovered.unfinished.is_empty());
        assert_eq!(*platform.shows.lock().unwrap(), []);
        assert!(!path.exists(), "the record still names them");
    }

    #[test]
    fn a_hidden_store_app_comes_back_when_its_process_reads_as_the_host() {
        for behaviour in [
            HidingBehaviour::Cloak,
            HidingBehaviour::Minimize,
            HidingBehaviour::Hide,
        ] {
            let path = record_path("store-app-frame");
            let (mut wm, platform) = manager(vec![WindowInfo {
                pid: 77,
                class: FRAME_WINDOW_CLASS.into(),
                ..window(1, "Settings")
            }]);
            wm.core.window_hiding_behaviour = behaviour;
            *wm.hidden.lock().unwrap() = Hidden::with_record(path.clone());
            wm.hide_window(Hwnd(1));
            assert_eq!(recorded(&path).len(), 1, "{behaviour:?}: not recorded");

            // Mochi was killed, and the frame answers with its host by now.
            change(&platform, 1, |w| w.pid = 10);
            let recovered = crate::recover::recover(platform.as_ref(), &path);
            assert_eq!(
                recovered.back,
                [Hwnd(1)],
                "{behaviour:?}: struck from the record and still off screen"
            );
            assert!(recovered.unfinished.is_empty(), "{behaviour:?}");
            assert_eq!(recorded(&path), [], "{behaviour:?}");
        }
    }

    #[test]
    fn a_rescued_window_that_comes_back_late_leaves_the_record() {
        let (mut wm, platform) = manager(vec![window(1, "A")]);
        let mut late = save_box();
        late.minimized = true;
        platform.windows.lock().unwrap().push(late);
        record(&wm.hidden).hide(Hwnd(50), HidingBehaviour::Minimize);
        platform.stays_hidden.lock().unwrap().push(Hwnd(50));
        assert!(!wm.handle_command(Command::RestoreWindows).0.is_ok());
        assert!(wm.we_hid(Hwnd(50)));

        // The restore was posted, and now its program gets to it.
        platform.windows.lock().unwrap()[1].minimized = false;
        wm.on_event(Event::RetileMonitor(1));
        assert!(!wm.we_hid(Hwnd(50)), "the next stop would restore it again");
    }

    #[test]
    fn a_rescue_that_fails_keeps_who_the_window_is() {
        let (mut wm, platform) = manager(vec![window(1, "A")]);
        platform.windows.lock().unwrap().push(save_box());
        let info = save_box();
        {
            let mut hidden = wm.hidden.lock().unwrap();
            hidden.identify(Hwnd(50), info.pid, &info.class);
            hidden.hide(Hwnd(50), HidingBehaviour::Hide);
        }
        platform.freeze(Hwnd(50));
        assert!(!wm.handle_command(Command::RestoreWindows).0.is_ok());
        let hidden = wm.hidden.lock().unwrap();
        assert_eq!(
            hidden.identity.get(&Hwnd(50)),
            Some(&(info.pid, info.class))
        );
    }

    /// Three tiles on one screen, the third one frozen.
    fn one_of_three_freezes() -> (WindowManager, Arc<FakePlatform>) {
        let (wm, platform) = manager_focused_on(
            vec![window(1, "Editor"), window(2, "Build"), window(3, "Frozen")],
            Hwnd(1),
        );
        platform.freeze(Hwnd(3));
        platform.clear_history();
        platform.asks.lock().unwrap().clear();
        (wm, platform)
    }

    fn waited(platform: &FakePlatform) -> Vec<Hwnd> {
        platform.waited.lock().unwrap().clone()
    }

    #[test]
    fn a_frozen_program_does_not_hold_up_the_layout() {
        let (mut wm, platform) = one_of_three_freezes();
        assert!(wm.handle_command(Command::Retile).0.is_ok());
        assert_eq!(waited(&platform), []);
        for hwnd in [1, 2, 3] {
            assert_eq!(
                platform.rect_of(Hwnd(hwnd)),
                wm.state().rect_for_window(WindowId(hwnd)),
                "window {hwnd} was not sent to its tile"
            );
        }
        let mut asked = platform.asks.lock().unwrap().clone();
        asked.sort();
        assert_eq!(asked, [Hwnd(1), Hwnd(2), Hwnd(3)], "asked more than once");

        platform.thaw();
        assert!(wm.handle_command(Command::Retile).0.is_ok());
        assert!(!platform.is_silent(Hwnd(3)), "it answers again");
    }

    #[test]
    fn a_key_leads_away_from_a_program_that_has_just_frozen() {
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Frozen"), window(2, "Build")], Hwnd(1));
        platform.freeze(Hwnd(1));
        platform.focused.lock().unwrap().clear();
        let answer = wm.handle_command(Command::CycleFocus {
            direction: mochi_client::CycleDirection::Next,
        });
        assert!(answer.0.is_ok());
        assert_eq!(waited(&platform), []);
        assert_eq!(platform.focused.lock().unwrap().as_slice(), &[Hwnd(2)]);
    }

    #[test]
    fn a_frozen_window_waits_for_nothing_on_a_workspace_switch() {
        for behaviour in [HidingBehaviour::Hide, HidingBehaviour::Minimize] {
            let (mut wm, platform) = one_of_three_freezes();
            wm.core.window_hiding_behaviour = behaviour;
            wm.handle_command(Command::FocusWorkspace { index: 1 });
            assert!(wm.we_hid(Hwnd(3)));
            alters(&platform, 3, |w| w.visible = false);

            wm.handle_command(Command::FocusWorkspace { index: 0 });
            // The show waits in the queue of the frozen program.
            alters(&platform, 3, |w| w.visible = false);
            assert_eq!(waited(&platform), []);
            assert!(wm.we_hid(Hwnd(3)), "nobody has seen it come back yet");
            // The next event of another window finds it still off screen.
            sends(&mut wm, WindowEventKind::Foreground, 2);
            assert!(wm.core.is_managed(WindowId(3)), "it lost its place");

            platform.thaw();
            alters(&platform, 3, |w| w.visible = true);
            // The first answer can come before its queue has run.
            sends(&mut wm, WindowEventKind::Foreground, 1);
            assert!(wm.we_hid(Hwnd(3)), "forgotten at the first answer");
            sends(&mut wm, WindowEventKind::Foreground, 2);
            assert!(!wm.we_hid(Hwnd(3)), "it is back and still in the record");
        }
    }

    #[test]
    fn the_way_out_keeps_what_a_frozen_program_did_not_confirm() {
        let platform = FakePlatform::new(vec![window(1, "A"), window(2, "Frozen")]);
        platform.freeze(Hwnd(2));
        let hidden = Mutex::new(Hidden::default());
        for hwnd in [Hwnd(1), Hwnd(2)] {
            hidden.lock().unwrap().hide(hwnd, HidingBehaviour::Hide);
            hidden.lock().unwrap().fade(hwnd);
        }
        restore(&platform, &hidden);
        assert_eq!(waited(&platform), []);
        let (owed, faded) = hidden.lock().unwrap().drain();
        assert_eq!(owed, [(Hwnd(2), HidingBehaviour::Hide)]);
        assert_eq!(faded, [Hwnd(2)]);
    }

    #[test]
    fn keys_and_stop_are_answered_while_a_program_is_frozen() {
        let platform = Arc::new(FakePlatform::new(vec![window(1, "A"), window(2, "Frozen")]));
        let (tx, rx) = std::sync::mpsc::channel();
        let (seen, sender) = (Arc::clone(&platform), tx.clone());
        let (ready, is_ready) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let state = State::new(PathBuf::from("none.json"), true);
            let mut wm = WindowManager::new(seen, sender, rx, state).unwrap();
            wm.core.window_hiding_behaviour = HidingBehaviour::Hide;
            ready.send(()).unwrap();
            let _ = wm.run();
        });
        is_ready.recv().unwrap();
        platform.freeze(Hwnd(2));
        for command in [
            Command::Retile,
            Command::FocusWorkspace { index: 1 },
            Command::FocusWorkspace { index: 0 },
            Command::Stop,
        ] {
            let name = command.name();
            let (reply, answer) = crate::events::Reply::channel();
            tx.send(Event::command(command, reply)).unwrap();
            let answered = answer.recv_timeout(std::time::Duration::from_secs(1));
            assert!(answered.is_ok(), "{name} was not answered");
        }
        assert_eq!(waited(&platform), []);
    }

    #[test]
    fn a_drag_over_other_windows_moves_no_focus() {
        let platform = Arc::new(FakePlatform::new(vec![window(1, "A"), window(2, "B")]));
        let (tx, rx) = std::sync::mpsc::channel();
        // Every window at a place of its own, so the pointer moves to it.
        let over = |hwnd| {
            *platform.cursor.lock().unwrap() = (hwnd as i32, 0);
            *platform.under_pointer.lock().unwrap() = Some(Hwnd(hwnd));
        };
        let held = |on| platform.button_held.store(on, Ordering::SeqCst);
        let reported = || {
            // Several looks at the pointer, so silence means something.
            std::thread::sleep(crate::events::mouse::POLL_INTERVAL * 4);
            rx.try_iter()
                .filter_map(|event| match event {
                    Event::MouseFocus { hwnd } => Some(hwnd.0),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        over(1);
        let seen: Arc<dyn Platform> = Arc::clone(&platform) as _;
        let mut tracker = crate::events::mouse::MouseTracker::start(tx, seen, true).unwrap();
        assert_eq!(reported(), [1]);
        held(true);
        over(2);
        assert_eq!(reported(), [0isize; 0], "in the middle of a drag");
        over(1);
        held(false);
        assert_eq!(reported(), [0isize; 0], "back where the drag began");
        held(true);
        over(2);
        held(false);
        assert_eq!(reported(), [2], "let go over another window");
        tracker.stop();
    }

    fn report(wm: &mut WindowManager, kind: WindowEventKind, hwnd: isize) {
        wm.on_event(Event::Window {
            kind,
            hwnd: Hwnd(hwnd),
        });
    }
    fn set(platform: &FakePlatform, hwnd: isize, f: impl Fn(&mut WindowInfo)) {
        f(platform
            .windows
            .lock()
            .unwrap()
            .iter_mut()
            .find(|w| w.hwnd == Hwnd(hwnd))
            .unwrap());
    }
    #[test]
    fn a_window_minimized_without_an_event_gives_its_tile_back() {
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Editor"), window(2, "Terminal")], Hwnd(1));
        set(&platform, 2, |w| w.minimized = true);
        report(&mut wm, WindowEventKind::Foreground, 1);
        assert!(
            !wm.core.is_managed(window_id(Hwnd(2))),
            "a minimized window still holds a tile"
        );
    }
    #[test]
    fn a_window_that_opens_maximized_does_not_hide_the_others() {
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Editor"), window(2, "Terminal")], Hwnd(1));
        platform.cloaks.lock().unwrap().clear();
        platform.user_maximizes(Hwnd(3));
        platform.windows.lock().unwrap().push(window(3, "Music"));
        report(&mut wm, WindowEventKind::Shown, 3);
        report(&mut wm, WindowEventKind::Foreground, 3);
        report(&mut wm, WindowEventKind::LocationChange, 3);
        let hid: Vec<_> = platform
            .cloaks
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.1)
            .map(|c| c.0)
            .collect();
        assert!(hid.is_empty(), "it hid {hid:?}");
    }
    #[test]
    fn a_window_restored_maximized_from_outside_goes_to_its_tile() {
        let mut music = window(3, "Music");
        music.minimized = true;
        let (mut wm, platform) = manager_focused_on(
            vec![window(1, "Editor"), window(2, "Terminal"), music],
            Hwnd(1),
        );
        assert!(!wm.core.is_managed(window_id(Hwnd(3))));
        platform.cloaks.lock().unwrap().clear();
        platform.user_maximizes(Hwnd(3));
        set(&platform, 3, |w| w.minimized = false);
        report(&mut wm, WindowEventKind::MinimizeEnd, 3);
        report(&mut wm, WindowEventKind::LocationChange, 3);
        assert!(
            !wm.state().workspace(0, 0).unwrap().is_maximized(),
            "taken as a maximize of the person"
        );
        assert!(
            platform.cloaks.lock().unwrap().iter().all(|c| !c.1),
            "it hid the others"
        );
    }
    #[test]
    fn a_redrawn_window_keeps_its_place_while_it_comes_back() {
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Editor"), window(2, "Browser")], Hwnd(1));
        wm.start_redraw(vec![Hwnd(2)]);
        set(&platform, 2, |w| w.minimized = true);
        report(&mut wm, WindowEventKind::MinimizeStart, 2);
        let batch = wm.next_redraw;
        wm.finish_redraw(batch);
        report(&mut wm, WindowEventKind::Foreground, 1);
        assert!(wm.core.is_managed(window_id(Hwnd(2))));
    }
    #[test]
    fn a_maximize_after_the_window_opened_is_still_followed() {
        let (mut wm, platform) = manager_focused_on(vec![window(1, "Editor")], Hwnd(1));
        platform.user_maximizes(Hwnd(3));
        platform
            .windows
            .lock()
            .unwrap()
            .insert(0, window(3, "Music"));
        report(&mut wm, WindowEventKind::Shown, 3);
        report(&mut wm, WindowEventKind::Foreground, 3);
        platform.user_restores(Hwnd(3));
        report(&mut wm, WindowEventKind::LocationChange, 3);
        platform.user_maximizes(Hwnd(3));
        report(&mut wm, WindowEventKind::LocationChange, 3);
        assert!(wm.state().workspace(0, 0).unwrap().is_maximized());
    }
    #[test]
    fn a_window_mochi_minimized_to_hide_it_keeps_its_place() {
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Editor"), window(2, "Browser")], Hwnd(1));
        wm.core.window_hiding_behaviour = HidingBehaviour::Minimize;
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        set(&platform, 1, |w| w.minimized = true);
        set(&platform, 2, |w| w.minimized = true);
        wm.handle_command(Command::FocusWorkspace { index: 0 });
        // the restore is posted and has not run in window 2 yet
        set(&platform, 1, |w| w.minimized = false);
        report(&mut wm, WindowEventKind::MinimizeEnd, 1);
        assert!(
            wm.core.is_managed(window_id(Hwnd(2))),
            "it lost its tile while its restore was on the way"
        );
    }

    /// Turns the clock of every wait back by the time a window is given.
    fn wait_is_over(wm: &mut WindowManager) {
        let past = std::time::Instant::now()
            .checked_sub(DISPLAY_SETTLE)
            .unwrap();
        wm.coming_back
            .values_mut()
            .for_each(|back| back.since = past);
        wm.arrived_maximized
            .values_mut()
            .flatten()
            .for_each(|told| told.at = past);
        wm.asked_again = None;
    }

    fn holds_a_tile(wm: &WindowManager, hwnd: isize) -> bool {
        wm.core.is_managed(window_id(Hwnd(hwnd)))
    }

    /// Editor in front, Browser minimized for a redraw and told to come back.
    fn browser_on_its_way_back() -> (WindowManager, Arc<FakePlatform>) {
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Editor"), window(2, "Browser")], Hwnd(1));
        wm.start_redraw(vec![Hwnd(2)]);
        report(&mut wm, WindowEventKind::MinimizeStart, 2);
        let batch = wm.next_redraw;
        platform.stays_hidden.lock().unwrap().push(Hwnd(2));
        wm.finish_redraw(batch);
        (wm, platform)
    }

    #[test]
    fn a_window_that_reports_its_restore_early_keeps_the_tile_it_gets() {
        let mut browser = window(2, "Browser");
        browser.minimized = true;
        let (mut wm, platform) = manager_focused_on(vec![window(1, "Editor"), browser], Hwnd(1));
        platform.stays_hidden.lock().unwrap().push(Hwnd(2));
        report(&mut wm, WindowEventKind::MinimizeEnd, 2);
        report(&mut wm, WindowEventKind::Foreground, 1);
        assert!(
            holds_a_tile(&wm, 2),
            "it still read minimized and lost the tile"
        );

        set(&platform, 2, |w| w.minimized = false);
        report(&mut wm, WindowEventKind::Foreground, 1);
        set(&platform, 2, |w| w.minimized = true);
        report(&mut wm, WindowEventKind::Foreground, 1);
        assert!(
            !holds_a_tile(&wm, 2),
            "minimized again, and it kept the tile"
        );
    }

    #[test]
    fn a_minimize_seen_before_its_event_ends_like_a_reported_one() {
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Editor"), window(2, "Terminal")], Hwnd(1));
        set(&platform, 2, |w| w.minimized = true);
        platform.shows.lock().unwrap().clear();
        report(&mut wm, WindowEventKind::MinimizeStart, 2);
        assert!(!holds_a_tile(&wm, 2));
        assert!(wm.minimized.contains(&Hwnd(2)));
        assert!(platform.shows.lock().unwrap().is_empty(), "it was raised");
        set(&platform, 2, |w| w.minimized = false);
        report(&mut wm, WindowEventKind::MinimizeEnd, 2);
        assert!(holds_a_tile(&wm, 2) && !wm.minimized.contains(&Hwnd(2)));
    }

    #[test]
    fn a_restore_that_never_lands_gives_the_tile_back_after_a_while() {
        let (mut wm, platform) = browser_on_its_way_back();
        report(&mut wm, WindowEventKind::Foreground, 1);
        assert!(holds_a_tile(&wm, 2), "let go before its time was over");

        platform.freeze(Hwnd(2));
        platform.ask(&[Hwnd(2)]);
        wait_is_over(&mut wm);
        wm.on_event(Event::ReturnCheck(Hwnd(2)));
        assert!(holds_a_tile(&wm, 2), "its program has not even answered");

        // The first answer can come before its queue has run.
        platform.thaw();
        wait_is_over(&mut wm);
        wm.on_event(Event::ReturnCheck(Hwnd(2)));
        wm.on_event(Event::ReturnCheck(Hwnd(2)));
        assert!(!holds_a_tile(&wm, 2), "nobody sees it, and it holds a tile");
        assert!(wm.minimized.contains(&Hwnd(2)));
    }

    #[test]
    fn a_window_minimized_by_the_user_on_its_way_back_stays_down() {
        let (mut wm, platform) = browser_on_its_way_back();
        platform.shows.lock().unwrap().clear();
        report(&mut wm, WindowEventKind::MinimizeStart, 2);
        assert!(!holds_a_tile(&wm, 2));
        report(&mut wm, WindowEventKind::Foreground, 1);
        assert!(platform.shows.lock().unwrap().is_empty(), "it was raised");
    }

    #[test]
    fn a_missed_minimize_while_paused_raises_nothing() {
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Editor"), window(2, "Terminal")], Hwnd(1));
        wm.handle_command(Command::TogglePause);
        platform.shows.lock().unwrap().clear();
        platform.clear_history();
        set(&platform, 2, |w| w.minimized = true);
        report(&mut wm, WindowEventKind::Foreground, 1);
        assert!(platform.shows.lock().unwrap().is_empty());
        assert!(platform.history.lock().unwrap().is_empty());
        wm.handle_command(Command::TogglePause);
        assert!(!holds_a_tile(&wm, 2));
        assert!(platform.shows.lock().unwrap().is_empty(), "it was raised");
    }

    #[test]
    fn a_hidden_window_whose_restore_never_lands_is_let_go_and_stays_recorded() {
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Editor"), window(2, "Browser")], Hwnd(1));
        wm.core.window_hiding_behaviour = HidingBehaviour::Minimize;
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        platform.stays_hidden.lock().unwrap().push(Hwnd(2));
        wm.handle_command(Command::FocusWorkspace { index: 0 });
        report(&mut wm, WindowEventKind::Foreground, 1);
        assert!(holds_a_tile(&wm, 2));
        wait_is_over(&mut wm);
        report(&mut wm, WindowEventKind::Foreground, 1);
        assert!(!holds_a_tile(&wm, 2));
        assert!(wm.we_hid(Hwnd(2)), "nothing knows that Mochi put it there");
    }

    /// Editor and Terminal tiled, then Music opens maximized behind them.
    fn music_opens_maximized() -> (WindowManager, Arc<FakePlatform>) {
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Editor"), window(2, "Terminal")], Hwnd(1));
        platform.shows.lock().unwrap().clear();
        platform.user_maximizes(Hwnd(3));
        platform.windows.lock().unwrap().push(window(3, "Music"));
        report(&mut wm, WindowEventKind::Shown, 3);
        (wm, platform)
    }

    fn is_maximized_here(wm: &WindowManager) -> bool {
        wm.state().workspace(0, 0).unwrap().is_maximized()
    }

    #[test]
    fn a_window_that_opens_maximized_behind_another_is_restored_without_activating() {
        let (_, platform) = music_opens_maximized();
        assert_eq!(
            *platform.shows.lock().unwrap(),
            [(Hwnd(3), ShowState::RestoreNoActivate)]
        );
        assert!(platform.rect_of(Hwnd(3)).is_some(), "it got no tile");
    }

    #[test]
    fn a_window_that_refuses_to_leave_its_maximize_is_followed_in_the_end() {
        let (mut wm, platform) = music_opens_maximized();
        report(&mut wm, WindowEventKind::Foreground, 3);
        report(&mut wm, WindowEventKind::LocationChange, 3);
        assert!(!is_maximized_here(&wm), "taken for a wish of the user");

        platform.freeze(Hwnd(3));
        platform.ask(&[Hwnd(3)]);
        wait_is_over(&mut wm);
        wm.on_event(Event::ReturnCheck(Hwnd(3)));
        assert!(!is_maximized_here(&wm), "its program has not even answered");

        // The first answer can come before its queue has run.
        platform.thaw();
        wait_is_over(&mut wm);
        wm.on_event(Event::ReturnCheck(Hwnd(3)));
        wm.on_event(Event::ReturnCheck(Hwnd(3)));
        assert!(is_maximized_here(&wm), "the model and the screen disagree");
        assert!(wm.arrived_maximized.is_empty());
    }

    #[test]
    fn a_window_that_opens_maximized_elsewhere_is_restored_when_its_place_is_shown() {
        let mut music = window(3, "Music");
        music.exe = "Music.exe".into();
        let (mut wm, platform) = manager_focused_on(vec![window(1, "Editor")], Hwnd(1));
        wm.handle_command(Command::WorkspaceRule {
            identifier: mochi_client::RuleIdentifier::Exe,
            id: "Music.exe".into(),
            monitor: 0,
            workspace: 1,
            initial_only: false,
            matching_strategy: mochi_client::MatchingStrategy::Equals,
        });
        platform.shows.lock().unwrap().clear();
        platform.user_maximizes(Hwnd(3));
        platform.windows.lock().unwrap().push(music);
        report(&mut wm, WindowEventKind::Shown, 3);
        assert!(
            platform.shows.lock().unwrap().is_empty(),
            "restored where nobody looks"
        );

        platform.clear_history();
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        report(&mut wm, WindowEventKind::LocationChange, 3);
        assert!(
            platform
                .shows
                .lock()
                .unwrap()
                .iter()
                .any(|(hwnd, _)| *hwnd == Hwnd(3))
        );
        assert!(platform.rect_of(Hwnd(3)).is_some(), "it got no tile");
        assert!(!wm.state().workspace(0, 1).unwrap().is_maximized());
    }

    #[test]
    fn a_window_that_opens_maximized_behind_a_monocle_waits_for_its_end() {
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Editor"), window(2, "Terminal")], Hwnd(1));
        wm.handle_command(Command::ToggleMonocle);
        platform.shows.lock().unwrap().clear();
        platform.user_maximizes(Hwnd(3));
        platform.windows.lock().unwrap().push(window(3, "Music"));
        report(&mut wm, WindowEventKind::Shown, 3);
        assert!(
            platform.shows.lock().unwrap().is_empty(),
            "it came to the front"
        );
        wm.handle_command(Command::ToggleMonocle);
        assert_eq!(platform.shows.lock().unwrap().len(), 1);
    }

    #[test]
    fn floating_and_paused_windows_keep_their_maximize() {
        let (mut wm, platform) = manager_focused_on(vec![window(1, "Editor")], Hwnd(1));
        wm.core.float_override = true;
        platform.shows.lock().unwrap().clear();
        platform.user_maximizes(Hwnd(3));
        platform.windows.lock().unwrap().push(window(3, "Music"));
        report(&mut wm, WindowEventKind::Shown, 3);
        assert!(holds_a_tile(&wm, 3), "not managed at all");
        assert!(wm.arrived_maximized.is_empty(), "it waits for a tile");
        wm.core.float_override = false;
        wm.handle_command(Command::TogglePause);
        platform.user_maximizes(Hwnd(4));
        platform.windows.lock().unwrap().push(window(4, "Video"));
        report(&mut wm, WindowEventKind::Shown, 4);
        assert!(platform.shows.lock().unwrap().is_empty());
    }

    #[test]
    fn windows_maximized_before_the_start_all_get_a_tile() {
        let platform = Arc::new(FakePlatform::new(vec![
            window(1, "Editor"),
            window(2, "Browser"),
        ]));
        platform.user_maximizes(Hwnd(1));
        platform.user_maximizes(Hwnd(2));
        let (mut wm, platform) = manager_over(platform);
        for hwnd in [1, 2] {
            report(&mut wm, WindowEventKind::Foreground, hwnd);
            report(&mut wm, WindowEventKind::LocationChange, hwnd);
            assert!(platform.rect_of(Hwnd(hwnd)).is_some(), "{hwnd} got no tile");
        }
        assert!(!is_maximized_here(&wm));
    }

    #[test]
    fn a_window_restored_to_its_maximize_before_it_reads_so_goes_to_its_tile() {
        let mut music = window(3, "Music");
        music.minimized = true;
        let (mut wm, platform) = manager_focused_on(vec![window(1, "Editor"), music], Hwnd(1));
        platform.stays_hidden.lock().unwrap().push(Hwnd(3));
        report(&mut wm, WindowEventKind::MinimizeEnd, 3);
        set(&platform, 3, |w| w.minimized = false);
        platform.user_maximizes(Hwnd(3));
        report(&mut wm, WindowEventKind::LocationChange, 3);
        report(&mut wm, WindowEventKind::Foreground, 3);
        report(&mut wm, WindowEventKind::LocationChange, 3);
        assert!(!is_maximized_here(&wm), "taken for a wish of the user");
        assert!(
            platform
                .shows
                .lock()
                .unwrap()
                .iter()
                .any(|(hwnd, _)| *hwnd == Hwnd(3))
        );
    }

    /// Three tiled windows with the keyboard on the third. The order tells a
    /// window that kept its place from one that was dropped and taken back.
    fn three_with_the_last_in_front() -> (WindowManager, Arc<FakePlatform>) {
        let (mut wm, platform) = manager_focused_on(
            vec![
                window(1, "Editor"),
                window(2, "Browser"),
                window(3, "Terminal"),
            ],
            Hwnd(1),
        );
        report(&mut wm, WindowEventKind::Foreground, 3);
        platform.focused.lock().unwrap().clear();
        platform.shows.lock().unwrap().clear();
        (wm, platform)
    }

    fn was_shown(platform: &FakePlatform, hwnd: isize) -> bool {
        let shows = platform.shows.lock().unwrap();
        shows.iter().any(|(shown, _)| *shown == Hwnd(hwnd))
    }

    #[test]
    fn a_redraws_minimize_that_lands_after_its_restore_costs_no_place() {
        let (mut wm, platform) = three_with_the_last_in_front();
        let before = tile_order(&wm);
        wm.start_redraw(vec![Hwnd(2)]);
        // Its thread is busy, so both calls wait in its queue.
        set(&platform, 2, |w| w.minimized = false);
        wm.finish_redraw(wm.next_redraw);
        set(&platform, 2, |w| w.minimized = true);
        report(&mut wm, WindowEventKind::MinimizeStart, 2);
        set(&platform, 2, |w| w.minimized = false);
        report(&mut wm, WindowEventKind::MinimizeEnd, 2);
        assert_eq!(tile_order(&wm), before);
    }

    #[test]
    fn a_window_the_user_minimizes_during_its_redraw_stays_down() {
        for reported in [true, false] {
            let (mut wm, platform) = three_with_the_last_in_front();
            wm.start_redraw(vec![Hwnd(2)]);
            report(&mut wm, WindowEventKind::MinimizeStart, 2);
            set(&platform, 2, |w| w.minimized = false);
            report(&mut wm, WindowEventKind::MinimizeEnd, 2);
            set(&platform, 2, |w| w.minimized = true);
            if reported {
                report(&mut wm, WindowEventKind::MinimizeStart, 2);
            } else {
                wm.on_event(Event::MinSizeCheck(Hwnd(99)));
            }
            platform.shows.lock().unwrap().clear();
            wm.finish_redraw(wm.next_redraw);
            assert!(!was_shown(&platform, 2), "reported {reported}: raised");
            assert!(!holds_a_tile(&wm, 2));
        }
    }

    #[test]
    fn a_redrawn_window_outside_the_layout_is_restored() {
        let (mut wm, platform) = three_with_the_last_in_front();
        report(&mut wm, WindowEventKind::Foreground, 2);
        wm.unmanage_foreground();
        wm.start_redraw(vec![Hwnd(2)]);
        report(&mut wm, WindowEventKind::MinimizeStart, 2);
        platform.shows.lock().unwrap().clear();
        wm.finish_redraw(wm.next_redraw);
        assert!(was_shown(&platform, 2), "left minimized for good");
    }

    #[test]
    fn a_hiding_minimize_that_lands_after_the_switch_back_costs_no_place() {
        let (mut wm, platform) = three_with_the_last_in_front();
        let before = tile_order(&wm);
        wm.core.window_hiding_behaviour = HidingBehaviour::Minimize;
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        for hwnd in [1, 2, 3] {
            set(&platform, hwnd, |w| w.minimized = false);
        }
        wm.handle_command(Command::FocusWorkspace { index: 0 });
        set(&platform, 2, |w| w.minimized = true);
        report(&mut wm, WindowEventKind::MinimizeStart, 2);
        set(&platform, 2, |w| w.minimized = false);
        report(&mut wm, WindowEventKind::MinimizeEnd, 2);
        assert_eq!(tile_order(&wm), before);
    }

    #[test]
    fn a_minimize_whose_event_was_lost_excuses_no_later_one() {
        let (mut wm, platform) = three_with_the_last_in_front();
        wm.start_redraw(vec![Hwnd(2)]);
        set(&platform, 2, |w| w.minimized = false);
        wm.finish_redraw(wm.next_redraw);
        wait_is_over(&mut wm);
        report(&mut wm, WindowEventKind::Foreground, 3);
        assert!(wm.coming_back.is_empty(), "still waited for");
        assert!(wm.minimize_unseen.is_empty(), "still expected");
        set(&platform, 2, |w| w.minimized = true);
        report(&mut wm, WindowEventKind::MinimizeStart, 2);
        assert!(!holds_a_tile(&wm, 2));
    }

    #[test]
    fn a_switch_while_a_redrawn_window_comes_back_costs_no_place() {
        for behaviour in [
            HidingBehaviour::Cloak,
            HidingBehaviour::Hide,
            HidingBehaviour::Minimize,
        ] {
            let (mut wm, platform) = three_with_the_last_in_front();
            let before = tile_order(&wm);
            wm.core.window_hiding_behaviour = behaviour;
            wm.start_redraw(vec![Hwnd(2)]);
            report(&mut wm, WindowEventKind::MinimizeStart, 2);
            platform.stays_hidden.lock().unwrap().push(Hwnd(2));
            wm.finish_redraw(wm.next_redraw);
            wm.handle_command(Command::FocusWorkspace { index: 1 });
            // Both restores are only posted to a program this slow.
            if behaviour == HidingBehaviour::Cloak {
                platform.stays_hidden.lock().unwrap().clear();
            }
            // A long stay on the other workspace is no refusal to come back.
            wait_is_over(&mut wm);
            wm.on_event(Event::MinSizeCheck(Hwnd(99)));
            assert!(holds_a_tile(&wm, 2), "{behaviour:?}: let go while away");
            wm.handle_command(Command::FocusWorkspace { index: 0 });
            set(&platform, 2, |w| {
                w.minimized = true;
                w.visible = true;
            });
            report(&mut wm, WindowEventKind::Foreground, 3);
            set(&platform, 2, |w| w.minimized = false);
            report(&mut wm, WindowEventKind::MinimizeEnd, 2);
            assert_eq!(tile_order(&wm), before, "{behaviour:?}");
        }
    }

    #[test]
    fn a_switch_before_a_taskbar_restore_lands_makes_its_maximize_no_wish() {
        let mut music = window(3, "Music");
        music.minimized = true;
        let (mut wm, platform) = manager_focused_on(
            vec![window(1, "Editor"), window(2, "Terminal"), music],
            Hwnd(1),
        );
        platform.stays_hidden.lock().unwrap().push(Hwnd(3));
        report(&mut wm, WindowEventKind::MinimizeEnd, 3);
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        set(&platform, 3, |w| w.minimized = false);
        platform.user_maximizes(Hwnd(3));
        report(&mut wm, WindowEventKind::LocationChange, 3);
        wm.handle_command(Command::FocusWorkspace { index: 0 });
        report(&mut wm, WindowEventKind::Foreground, 3);
        report(&mut wm, WindowEventKind::LocationChange, 3);
        assert!(!is_maximized_here(&wm), "the others were hidden");
        assert!(was_shown(&platform, 3), "nobody took it to its tile");
    }

    #[test]
    fn a_window_the_user_minimizes_on_its_way_back_stays_down() {
        let (mut wm, platform) = three_with_the_last_in_front();
        wm.core.window_hiding_behaviour = HidingBehaviour::Minimize;
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        for hwnd in [1, 2, 3] {
            report(&mut wm, WindowEventKind::MinimizeStart, hwnd);
        }
        platform.stays_hidden.lock().unwrap().push(Hwnd(2));
        wm.handle_command(Command::FocusWorkspace { index: 0 });
        platform.stays_hidden.lock().unwrap().clear();
        platform.shows.lock().unwrap().clear();
        // Down again before the event of its return was read.
        report(&mut wm, WindowEventKind::MinimizeEnd, 2);
        report(&mut wm, WindowEventKind::MinimizeStart, 2);
        assert!(!holds_a_tile(&wm, 2), "holds a tile nobody sees");
        assert!(!wm.we_hid(Hwnd(2)), "taken for a window Mochi hid");
        wait_is_over(&mut wm);
        report(&mut wm, WindowEventKind::Foreground, 1);
        assert!(!was_shown(&platform, 2), "raised unasked");
    }

    #[test]
    fn a_restore_that_never_happened_is_not_asked_for_a_second_time() {
        let (mut wm, platform) = three_with_the_last_in_front();
        wm.core.window_hiding_behaviour = HidingBehaviour::Minimize;
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        for hwnd in [1, 2, 3] {
            report(&mut wm, WindowEventKind::MinimizeStart, hwnd);
        }
        platform.stays_hidden.lock().unwrap().push(Hwnd(2));
        wm.handle_command(Command::FocusWorkspace { index: 0 });
        platform.shows.lock().unwrap().clear();
        wait_is_over(&mut wm);
        report(&mut wm, WindowEventKind::Foreground, 3);
        assert!(!holds_a_tile(&wm, 2));
        assert!(!was_shown(&platform, 2), "raised late and unasked");
    }

    #[test]
    fn an_arrival_that_is_slow_to_come_back_from_a_hide_still_gets_its_tile() {
        for behaviour in [HidingBehaviour::Minimize, HidingBehaviour::Hide] {
            let mut music = window(3, "Music");
            music.exe = "Music.exe".into();
            let (mut wm, platform) = manager_focused_on(vec![window(1, "Editor")], Hwnd(1));
            wm.core.window_hiding_behaviour = behaviour;
            wm.handle_command(Command::WorkspaceRule {
                identifier: mochi_client::RuleIdentifier::Exe,
                id: "Music.exe".into(),
                monitor: 0,
                workspace: 1,
                initial_only: false,
                matching_strategy: mochi_client::MatchingStrategy::Equals,
            });
            platform.user_maximizes(Hwnd(3));
            platform.windows.lock().unwrap().push(music);
            report(&mut wm, WindowEventKind::Shown, 3);
            if behaviour == HidingBehaviour::Minimize {
                platform.user_restores(Hwnd(3));
                report(&mut wm, WindowEventKind::MinimizeStart, 3);
            }
            platform.stays_hidden.lock().unwrap().push(Hwnd(3));
            wm.handle_command(Command::FocusWorkspace { index: 1 });
            platform.stays_hidden.lock().unwrap().clear();
            platform.shows.lock().unwrap().clear();
            set(&platform, 3, |w| {
                w.minimized = false;
                w.visible = true;
            });
            platform.user_maximizes(Hwnd(3));
            wm.on_event(Event::MinSizeCheck(Hwnd(99)));
            assert!(was_shown(&platform, 3), "{behaviour:?}: left maximized");
        }
    }

    #[test]
    fn a_missed_minimize_leaves_the_keyboard_where_the_user_went() {
        let (mut wm, platform) = three_with_the_last_in_front();
        set(&platform, 3, |w| w.minimized = true);
        // The platform already names the first window as the one in front.
        report(&mut wm, WindowEventKind::Foreground, 1);
        assert!(!holds_a_tile(&wm, 3));
        assert!(platform.focused.lock().unwrap().iter().all(|h| h.0 == 1));
    }

    #[test]
    fn minimizing_everything_brings_nothing_back_up() {
        for reported in [true, false] {
            let (mut wm, platform) = three_with_the_last_in_front();
            // In front of the others in the order they are let go of.
            report(&mut wm, WindowEventKind::Foreground, 1);
            for hwnd in [1, 2, 3] {
                set(&platform, hwnd, |w| w.minimized = true);
            }
            if reported {
                for hwnd in [3, 1, 2] {
                    report(&mut wm, WindowEventKind::MinimizeStart, hwnd);
                }
            } else {
                wm.on_event(Event::MinSizeCheck(Hwnd(99)));
            }
            assert!(tile_order(&wm).is_empty());
            let focused = platform.focused.lock().unwrap().clone();
            assert!(focused.is_empty(), "reported {reported}: {focused:?}");
        }
    }

    #[test]
    fn a_refusal_behind_another_window_is_followed_at_the_click() {
        let (mut wm, platform) = music_opens_maximized();
        report(&mut wm, WindowEventKind::Foreground, 1);
        wait_is_over(&mut wm);
        wm.on_event(Event::ReturnCheck(Hwnd(3)));
        assert!(
            !is_maximized_here(&wm),
            "followed while nobody looked at it"
        );
        platform.user_maximizes(Hwnd(3));
        report(&mut wm, WindowEventKind::Foreground, 3);
        assert!(is_maximized_here(&wm));
    }

    #[test]
    fn a_refusal_behind_another_window_gets_the_stronger_restore_in_front() {
        let (mut wm, platform) = music_opens_maximized();
        platform.user_maximizes(Hwnd(3));
        platform.shows.lock().unwrap().clear();
        wait_is_over(&mut wm);
        platform.windows.lock().unwrap().rotate_right(1);
        report(&mut wm, WindowEventKind::Foreground, 3);
        assert!(!is_maximized_here(&wm), "followed without a real try");
        assert_eq!(
            platform.shows.lock().unwrap().as_slice(),
            [(Hwnd(3), ShowState::Restore)]
        );
        platform.user_maximizes(Hwnd(3));
        wait_is_over(&mut wm);
        report(&mut wm, WindowEventKind::Foreground, 3);
        assert!(is_maximized_here(&wm), "tried for good");
    }

    #[test]
    fn a_refusal_is_followed_when_only_its_position_is_reported() {
        let (mut wm, platform) = music_opens_maximized();
        report(&mut wm, WindowEventKind::Foreground, 3);
        platform.user_maximizes(Hwnd(3));
        wait_is_over(&mut wm);
        report(&mut wm, WindowEventKind::LocationChange, 3);
        assert!(is_maximized_here(&wm));
    }

    #[test]
    fn a_refusal_that_runs_out_during_a_pause_is_followed_after_it() {
        let (mut wm, _platform) = music_opens_maximized();
        report(&mut wm, WindowEventKind::Foreground, 3);
        wm.handle_command(Command::TogglePause);
        wait_is_over(&mut wm);
        wm.on_event(Event::ReturnCheck(Hwnd(3)));
        wm.handle_command(Command::TogglePause);
        report(&mut wm, WindowEventKind::Foreground, 3);
        assert!(is_maximized_here(&wm));
    }

    #[test]
    fn a_redraw_makes_an_arrivals_maximize_no_wish() {
        let (mut wm, platform) = music_opens_maximized();
        report(&mut wm, WindowEventKind::Foreground, 3);
        wm.start_redraw(vec![Hwnd(3)]);
        platform.user_restores(Hwnd(3));
        report(&mut wm, WindowEventKind::MinimizeStart, 3);
        report(&mut wm, WindowEventKind::LocationChange, 3);
        wm.finish_redraw(wm.next_redraw);
        platform.user_maximizes(Hwnd(3));
        platform.shows.lock().unwrap().clear();
        report(&mut wm, WindowEventKind::MinimizeEnd, 3);
        report(&mut wm, WindowEventKind::LocationChange, 3);
        assert!(!is_maximized_here(&wm));
        assert!(was_shown(&platform, 3), "not told to leave it again");
    }

    #[test]
    fn with_tiling_off_a_window_that_opens_maximized_counts_as_maximized() {
        let (mut wm, platform) = manager_focused_on(vec![window(1, "Editor")], Hwnd(1));
        wm.handle_command(Command::ToggleTiling);
        platform.user_maximizes(Hwnd(3));
        platform.windows.lock().unwrap().push(window(3, "Music"));
        report(&mut wm, WindowEventKind::Shown, 3);
        report(&mut wm, WindowEventKind::Foreground, 3);
        report(&mut wm, WindowEventKind::LocationChange, 3);
        assert!(wm.arrived_maximized.is_empty(), "waits for a tile");
        assert!(is_maximized_here(&wm));
    }

    #[test]
    fn manage_takes_a_maximized_window_to_a_tile() {
        let (mut wm, platform) = three_with_the_last_in_front();
        report(&mut wm, WindowEventKind::Foreground, 1);
        wm.unmanage_foreground();
        platform.user_maximizes(Hwnd(1));
        report(&mut wm, WindowEventKind::Foreground, 1);
        wm.handle_command(Command::Manage);
        assert!(holds_a_tile(&wm, 1));
        report(&mut wm, WindowEventKind::LocationChange, 1);
        assert!(!is_maximized_here(&wm), "the others were hidden");
    }

    #[test]
    fn a_game_that_opens_over_a_monocled_window_stays_on_screen() {
        let (mut wm, platform) = manager_focused_on(vec![window(1, "Browser")], Hwnd(1));
        wm.handle_command(Command::ToggleMonocle);
        platform.windows.lock().unwrap().push(window(2, "Game"));
        goes_fullscreen(&platform, Hwnd(2), main_screen().size);

        wm.on_window_event(WindowEventKind::Shown, Hwnd(2));
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(2));

        assert!(wm.core.visible_window_ids().contains(&WindowId(2)));
        assert!(!wm.we_hid(Hwnd(2)), "in view in the model and hidden");
    }

    /// Two tiles on the main screen and one on the other, with window 1 in the
    /// hand while its workspace is left.
    fn left_with_a_tile_in_the_hand() -> (WindowManager, Arc<FakePlatform>) {
        let (mut wm, platform) = manager_on_focused_on(
            vec![
                window(1, "One"),
                window(2, "Two"),
                window_on_portrait(3, "Three"),
            ],
            vec![main_screen(), portrait_screen()],
            Hwnd(1),
        );
        wm.on_window_event(WindowEventKind::MoveSizeStart, Hwnd(1));
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        assert!(wm.we_hid(Hwnd(1)) && wm.we_hid(Hwnd(2)));
        (wm, platform)
    }

    /// Every window the model shows is on screen, and no other one is.
    fn assert_the_screen_agrees(wm: &WindowManager) {
        let shown = wm.core.visible_window_ids();
        for id in wm.core.all_window_ids() {
            assert_eq!(shown.contains(&id), !wm.we_hid(handle(id)), "{id:?}");
        }
    }

    #[test]
    fn a_tile_let_go_after_its_workspace_was_left_strands_no_window() {
        // Over the other screen, and over the tile its neighbour had.
        for (x, y) in [(4000, 100), (3000, 1000), (100, 100)] {
            let (mut wm, platform) = left_with_a_tile_in_the_hand();
            platform.points_at(x, y);
            wm.on_window_event(WindowEventKind::MoveSizeEnd, Hwnd(1));
            assert_the_screen_agrees(&wm);
            assert_eq!(wm.core.locate_window(WindowId(1)), Some((0, 0)));
            wm.handle_command(Command::FocusWorkspace { index: 0 });
            assert_the_screen_agrees(&wm);
        }
    }

    #[test]
    fn a_floating_window_let_go_after_its_workspace_was_left_strands_no_window() {
        let (mut wm, platform) = manager_on_focused_on(
            vec![
                window(1, "One"),
                window(2, "Two"),
                window_on_portrait(3, "Three"),
            ],
            vec![main_screen(), portrait_screen()],
            Hwnd(1),
        );
        wm.handle_command(Command::ToggleFloat);
        wm.on_window_event(WindowEventKind::MoveSizeStart, Hwnd(1));
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        change(&platform, 1, |w| w.monitor = Some(MonitorId(2)));
        platform.points_at(4000, 100);
        wm.on_window_event(WindowEventKind::MoveSizeEnd, Hwnd(1));
        assert_the_screen_agrees(&wm);
    }

    fn keyboard_moves(platform: &FakePlatform) -> (Vec<Hwnd>, usize) {
        (
            platform.focused.lock().unwrap().clone(),
            platform.desktop_focus.load(Ordering::SeqCst),
        )
    }

    #[test]
    fn a_start_leaves_the_keyboard_where_it_is() {
        for front in 0..3 {
            let mut windows = vec![
                window(1, "Editor"),
                window(2, "Mail"),
                window_on_portrait(3, "Music"),
            ];
            // The fake has its first window in front.
            windows.swap(0, front);
            let held = windows[0].hwnd;
            let (wm, platform) = manager_on(windows, vec![main_screen(), portrait_screen()]);
            assert_eq!(keyboard_moves(&platform), (vec![], 0), "{held} in front");
            assert_eq!(wm.core.focused_window_id(), Some(window_id(held)));
        }
    }

    #[test]
    fn leaving_a_pause_by_key_leaves_the_keyboard_with_the_window_in_front() {
        for game in [false, true] {
            let (mut wm, platform) =
                manager_focused_on(vec![window(1, "Game"), window(2, "Editor")], Hwnd(1));
            if game {
                goes_fullscreen(&platform, Hwnd(1), main_screen().size);
                sends(&mut wm, WindowEventKind::LocationChange, 1);
            }
            sends(&mut wm, WindowEventKind::Foreground, 1);
            wm.handle_command(Command::TogglePause);
            platform.windows.lock().unwrap().push(window(3, "Chat"));
            sends(&mut wm, WindowEventKind::Created, 3);
            platform.focused.lock().unwrap().clear();
            wm.handle_command(Command::TogglePause);
            assert_eq!(keyboard_moves(&platform), (vec![], 0), "game: {game}");
            assert_eq!(
                wm.core.focused_window_id(),
                Some(WindowId(1)),
                "game: {game}"
            );
            // And the next key moves it again.
            wm.handle_command(Command::CycleFocus {
                direction: mochi_client::CycleDirection::Next,
            });
            assert_eq!(platform.focused.lock().unwrap().len(), 1, "game: {game}");
        }
    }

    #[test]
    fn leaving_game_mode_by_key_leaves_the_keyboard_with_the_game() {
        let _guard = game_mode_guard();
        let (mut wm, platform) = manager(vec![window(1, "Game"), window(2, "Editor")]);
        let tx = wm.tx.clone();
        wm.hotkeys = Some(HotkeyDaemon::start(tx, mochi_hotkey::Bindings::default()).unwrap());
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        sends(&mut wm, WindowEventKind::LocationChange, 1);
        sends(&mut wm, WindowEventKind::Foreground, 1);
        wm.handle_command(Command::ToggleGameMode);
        platform.windows.lock().unwrap().push(window(3, "Chat"));
        sends(&mut wm, WindowEventKind::Created, 3);
        platform.focused.lock().unwrap().clear();
        wm.handle_command(Command::ToggleGameMode);
        assert_eq!(keyboard_moves(&platform), (vec![], 0));
    }

    #[test]
    fn a_rule_that_takes_a_window_in_leaves_the_keyboard() {
        let mut odd = window(2, "Tool");
        odd.ex_style |= crate::platform::types::ex_style::WS_EX_TOOLWINDOW;
        let (mut wm, platform) = manager_focused_on(vec![window(1, "Terminal"), odd], Hwnd(1));
        assert!(!wm.core.is_managed(WindowId(2)));
        platform.focused.lock().unwrap().clear();
        let class = platform.window_info(Hwnd(2)).unwrap().class;
        let said = wm.handle_command(Command::ManageRule {
            identifier: mochi_client::RuleIdentifier::Class,
            id: class,
            matching_strategy: mochi_client::MatchingStrategy::Equals,
        });
        assert!(wm.core.is_managed(WindowId(2)), "{said:?}");
        assert_eq!(keyboard_moves(&platform), (vec![], 0));
        assert_eq!(wm.core.focused_window_id(), Some(WindowId(1)));
    }

    #[test]
    fn a_window_hidden_already_when_its_screen_goes_comes_back() {
        use HidingBehaviour::{Cloak, Hide, Minimize};
        // How it was hidden, and what the setting says once the screen goes.
        // The first is Explorer restarting, when nothing can be cloaked.
        for (first, then) in [
            (Cloak, Cloak),
            (Cloak, Hide),
            (Minimize, Cloak),
            (Hide, Cloak),
        ] {
            let (mut wm, platform) = manager_on(
                vec![window(1, "Editor"), window_on_portrait(7, "Mail")],
                vec![main_screen(), portrait_screen()],
            );
            wm.core.window_hiding_behaviour = first;
            wm.handle_command(Command::FocusMonitor { index: 0 });
            wm.handle_command(Command::FocusWorkspace { index: 1 });
            // The fake notes a cloak and does not carry it out.
            set_fake_cloaked(&platform, Hwnd(1), first == Cloak);
            if first == then {
                platform.shell_away.lock().unwrap().push(Hwnd(1));
            }
            wm.core.window_hiding_behaviour = then;
            platform.set_monitors(vec![main_screen()]);
            wm.on_monitor_event(MonitorEventKind::DisplayChange);
            platform.shell_away.lock().unwrap().clear();
            wm.handle_command(Command::FocusWorkspace { index: 0 });

            if first == Cloak {
                assert_eq!(
                    cloak_calls(&platform, Hwnd(1)),
                    [true, false],
                    "{first:?}, {then:?}"
                );
                set_fake_cloaked(&platform, Hwnd(1), false);
            }
            assert!(platform.is_on_screen(Hwnd(1)), "{first:?}, {then:?}");
            assert!(!platform.is_minimized(Hwnd(1)), "{first:?}, {then:?}");
            assert!(!wm.we_hid(Hwnd(1)), "{first:?}, {then:?}");
        }
    }

    #[test]
    fn a_hidden_window_that_showed_itself_is_hidden_again() {
        let (mut wm, platform) = manager_focused_on(vec![window(1, "Editor")], Hwnd(1));
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        set_fake_cloaked(&platform, Hwnd(1), true);
        wm.hide_window(Hwnd(1));
        assert_eq!(cloak_calls(&platform, Hwnd(1)), [true], "hidden already");
        set_fake_cloaked(&platform, Hwnd(1), false);
        wm.hide_window(Hwnd(1));
        assert_eq!(cloak_calls(&platform, Hwnd(1)), [true, true]);
    }

    /// A maximized window on the other screen, a game in front on this one.
    fn a_game_beside_a_maximized_window() -> (WindowManager, Arc<FakePlatform>) {
        let (mut wm, platform) = two_screens();
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(3));
        wm.handle_command(Command::ToggleMaximize);
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        wm.on_window_event(WindowEventKind::LocationChange, Hwnd(1));
        wm.on_window_event(WindowEventKind::Foreground, Hwnd(1));
        platform.shows.lock().unwrap().clear();
        (wm, platform)
    }

    #[test]
    fn a_window_that_opens_restores_the_maximized_one_without_the_keyboard() {
        for paused in [false, true] {
            let (mut wm, platform) = a_game_beside_a_maximized_window();
            if paused {
                wm.handle_command(Command::TogglePause);
            }
            platform
                .windows
                .lock()
                .unwrap()
                .push(window_on_portrait(4, "Chat"));
            wm.on_window_event(WindowEventKind::Created, Hwnd(4));
            if paused {
                wm.handle_command(Command::TogglePause);
            }
            let shows = platform.shows.lock().unwrap().clone();
            assert!(
                shows.contains(&(Hwnd(3), ShowState::RestoreNoActivate)),
                "{paused}: {shows:?}"
            );
            assert!(
                !shows.contains(&(Hwnd(3), ShowState::Restore)),
                "{paused}: {shows:?}"
            );
        }
    }

    #[test]
    fn a_game_that_opens_over_a_maximized_window_keeps_the_keyboard() {
        let (mut wm, platform) = manager(vec![window(1, "Launcher")]);
        wm.handle_command(Command::ToggleMaximize);
        platform.shows.lock().unwrap().clear();
        platform
            .windows
            .lock()
            .unwrap()
            .insert(0, window(2, "Game"));
        goes_fullscreen(&platform, Hwnd(2), main_screen().size);
        sends(&mut wm, WindowEventKind::Foreground, 2);
        let shows = platform.shows.lock().unwrap().clone();
        assert!(!shows.contains(&(Hwnd(1), ShowState::Restore)), "{shows:?}");
    }

    #[test]
    fn a_video_that_fills_the_screen_is_restored_only_once_it_ends() {
        let (mut wm, platform) = manager(vec![window(1, "Browser")]);
        wm.handle_command(Command::ToggleMaximize);
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        sends(&mut wm, WindowEventKind::LocationChange, 1);
        platform.shows.lock().unwrap().clear();
        platform.windows.lock().unwrap().push(window(2, "Chat"));
        sends(&mut wm, WindowEventKind::Created, 2);
        assert_eq!(platform.shows.lock().unwrap().clone(), []);

        // It goes back to what it was before the video: maximized.
        platform.user_maximizes(Hwnd(1));
        give_back_after_fullscreen(&mut wm, &platform, Hwnd(1));
        sends(&mut wm, WindowEventKind::Foreground, 1);
        assert!(!is_maximized_here(&wm));
        let shows = platform.shows.lock().unwrap().clone();
        assert!(shows.contains(&(Hwnd(1), ShowState::Restore)), "{shows:?}");
    }

    #[test]
    fn a_window_stacked_onto_the_one_typed_in_does_not_hide_it() {
        use mochi_core::model::WindowContainerBehaviour::Append;
        // Taken in as a pause ends, by a rule, and at a start.
        let (mut wm, platform) = manager_focused_on(vec![window(1, "Editor")], Hwnd(1));
        wm.core.window_container_behaviour = Append;
        wm.handle_command(Command::TogglePause);
        platform.windows.lock().unwrap().push(window(3, "Chat"));
        sends(&mut wm, WindowEventKind::Created, 3);
        wm.handle_command(Command::TogglePause);
        assert!(!wm.we_hid(Hwnd(1)) && wm.we_hid(Hwnd(3)), "after a pause");
        assert_eq!(keyboard_moves(&platform).1, 0, "after a pause");
        assert_the_screen_agrees(&wm);

        let mut odd = window(2, "Tool");
        odd.ex_style |= crate::platform::types::ex_style::WS_EX_TOOLWINDOW;
        let class = odd.class.clone();
        let (mut wm, platform) = manager_focused_on(vec![window(1, "Terminal"), odd], Hwnd(1));
        wm.core.window_container_behaviour = Append;
        wm.handle_command(Command::ManageRule {
            identifier: mochi_client::RuleIdentifier::Class,
            id: class,
            matching_strategy: mochi_client::MatchingStrategy::Equals,
        });
        assert!(!wm.we_hid(Hwnd(1)) && wm.we_hid(Hwnd(2)), "after a rule");
        assert_eq!(keyboard_moves(&platform).1, 0, "after a rule");
        assert_the_screen_agrees(&wm);
    }

    #[test]
    fn a_window_that_came_to_the_front_in_a_pause_is_not_left_hidden() {
        for chat in [false, true] {
            let (mut wm, platform) =
                manager_focused_on(vec![window(1, "Mail"), window(2, "Editor")], Hwnd(1));
            wm.handle_command(Command::MoveToWorkspace { index: 1 });
            wm.handle_command(Command::FocusWorkspace { index: 0 });
            assert!(wm.we_hid(Hwnd(1)));
            sends(&mut wm, WindowEventKind::Foreground, 2);
            wm.handle_command(Command::TogglePause);
            // Mail brings itself to the front, where the fake has it.
            sends(&mut wm, WindowEventKind::Foreground, 1);
            if chat {
                platform.windows.lock().unwrap().push(window(3, "Chat"));
                sends(&mut wm, WindowEventKind::Created, 3);
            }
            wm.handle_command(Command::TogglePause);
            assert!(!wm.we_hid(Hwnd(1)), "chat: {chat}");
        }
    }

    #[test]
    fn leaving_a_pause_on_an_empty_workspace_stays_on_it() {
        // Windows can still name the window Mochi has just hidden as the one in front.
        let (mut wm, platform) = manager_focused_on(vec![window(1, "Editor")], Hwnd(1));
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        assert!(wm.we_hid(Hwnd(1)));
        assert_eq!(platform.foreground_window(), Some(Hwnd(1)));
        wm.handle_command(Command::TogglePause);
        wm.handle_command(Command::TogglePause);
        assert!(
            wm.we_hid(Hwnd(1)),
            "the pause brought the old workspace back"
        );
        assert!(wm.core.visible_window_ids().is_empty());
    }

    #[test]
    fn a_window_still_on_its_way_back_is_told_to_hide_again() {
        for behaviour in [HidingBehaviour::Hide, HidingBehaviour::Minimize] {
            let (mut wm, platform) = manager_focused_on(vec![window(1, "Slow")], Hwnd(1));
            wm.core.window_hiding_behaviour = behaviour;
            wm.handle_command(Command::FocusWorkspace { index: 1 });
            // The restore is posted, and its program takes longer than Mochi waits.
            platform.stays_hidden.lock().unwrap().push(Hwnd(1));
            wm.handle_command(Command::FocusWorkspace { index: 0 });
            assert!(wm.we_hid(Hwnd(1)), "{behaviour:?}: still owed");
            platform.shows.lock().unwrap().clear();
            wm.handle_command(Command::FocusWorkspace { index: 1 });
            // Windows carries out posted calls in order: only one sent after the restore wins over it.
            let told = platform.shows.lock().unwrap().clone();
            assert!(
                told.iter()
                    .any(|(h, s)| *h == Hwnd(1)
                        && matches!(s, ShowState::Hide | ShowState::Minimize)),
                "{behaviour:?}: the late restore puts it on screen"
            );
        }
    }

    #[test]
    fn a_window_on_its_way_back_is_hidden_the_way_it_was_hidden_first() {
        use HidingBehaviour::{Cloak, Hide, Minimize};
        for (first, then, state) in [
            (Hide, Cloak, ShowState::Hide),
            (Hide, Minimize, ShowState::Hide),
            (Minimize, Cloak, ShowState::Minimize),
            (Minimize, Hide, ShowState::Minimize),
        ] {
            let (mut wm, platform) = manager_focused_on(vec![window(1, "Slow")], Hwnd(1));
            wm.core.window_hiding_behaviour = first;
            wm.handle_command(Command::FocusWorkspace { index: 1 });
            platform.stays_hidden.lock().unwrap().push(Hwnd(1));
            wm.handle_command(Command::FocusWorkspace { index: 0 });
            wm.core.window_hiding_behaviour = then;
            platform.shows.lock().unwrap().clear();
            wm.handle_command(Command::FocusWorkspace { index: 1 });
            let told = platform.shows.lock().unwrap().clone();
            assert!(
                told.contains(&(Hwnd(1), state)),
                "{first:?}, {then:?}: {told:?}"
            );
            assert_eq!(record(&wm.hidden).behaviour_of(Hwnd(1)), Some(first));
        }
    }

    #[test]
    fn a_window_that_is_hidden_and_not_on_its_way_is_not_told_twice() {
        for behaviour in [HidingBehaviour::Hide, HidingBehaviour::Minimize] {
            let (mut wm, platform) = manager_focused_on(vec![window(1, "Editor")], Hwnd(1));
            wm.core.window_hiding_behaviour = behaviour;
            wm.handle_command(Command::FocusWorkspace { index: 1 });
            platform.shows.lock().unwrap().clear();
            // A second minimize raises no event, and the note it leaves would
            // pass the next one the user makes off as Mochi's.
            wm.hide_window(Hwnd(1));
            assert_eq!(platform.shows.lock().unwrap().clone(), [], "{behaviour:?}");
        }
    }

    // --- a tile that goes fullscreen on another screen -------------------

    /// Window 1, a tile on the main screen, covers the portrait one.
    fn plays_on_the_other_screen(wm: &mut WindowManager, platform: &FakePlatform) {
        change(platform, 1, |w| w.monitor = Some(MonitorId(2)));
        goes_fullscreen(platform, Hwnd(1), portrait_screen().size);
        sends(wm, WindowEventKind::LocationChange, 1);
        assert_eq!(wm.fullscreen.get(&Hwnd(1)), Some(&1));
    }

    /// Runs every retile that is still owed.
    fn settle_retiles(wm: &mut WindowManager) {
        while let Ok(event) = wm.rx.recv_timeout(SLOW_APPLICATION_SETTLE * 2) {
            wm.on_event(event);
        }
    }

    fn placed_last(platform: &FakePlatform, hwnd: isize) -> Rect {
        platform.rect_of(Hwnd(hwnd)).unwrap()
    }

    #[test]
    fn a_tile_that_goes_fullscreen_on_another_screen_belongs_to_it() {
        let (mut wm, platform) = two_screens();
        let half = placed_last(&platform, 2);
        plays_on_the_other_screen(&mut wm, &platform);
        settle_retiles(&mut wm);
        assert_eq!(screen_of(&wm, 1), Some(1));
        assert!(
            placed_last(&platform, 2).width() > half.width(),
            "the tile left behind is filled"
        );

        // A switch on the first screen leaves the game, one on its own hides it.
        sends(&mut wm, WindowEventKind::Foreground, 2);
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        assert!(!wm.we_hid(Hwnd(1)) && wm.we_hid(Hwnd(2)));
        wm.handle_command(Command::FocusMonitor { index: 1 });
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        assert!(wm.we_hid(Hwnd(1)));
        wm.handle_command(Command::FocusWorkspace { index: 0 });
        assert!(!wm.we_hid(Hwnd(1)));
        assert_the_screen_agrees(&wm);
    }

    #[test]
    fn a_tile_goes_back_to_its_old_screen_when_its_fullscreen_ends() {
        let (mut wm, platform) = two_screens();
        let tiles = |platform: &FakePlatform| [1, 2, 3].map(|w| placed_last(platform, w));
        let before = tiles(&platform);
        plays_on_the_other_screen(&mut wm, &platform);
        give_back_after_fullscreen(&mut wm, &platform, Hwnd(1));
        settle_retiles(&mut wm);
        assert_eq!(wm.core.locate_window(WindowId(1)), Some((0, 0)));
        assert_eq!(tiles(&platform), before);
        assert!(!wm.is_floating(WindowId(1)));
        assert!(wm.homes.is_empty());
        assert_the_screen_agrees(&wm);
    }

    #[test]
    fn a_tile_out_of_a_stack_goes_back_into_it() {
        let (mut wm, platform) = two_screens();
        wm.handle_command(Command::StackAll);
        sends(&mut wm, WindowEventKind::Foreground, 1);
        assert!(wm.we_hid(Hwnd(2)));
        plays_on_the_other_screen(&mut wm, &platform);
        assert!(!wm.we_hid(Hwnd(2)), "the next one of the stack shows");
        give_back_after_fullscreen(&mut wm, &platform, Hwnd(1));
        settle_retiles(&mut wm);
        assert_eq!(wm.core.workspace(0, 0).unwrap().containers().len(), 1);
        assert!(wm.we_hid(Hwnd(2)) && !wm.we_hid(Hwnd(1)));
    }

    #[test]
    fn a_tile_whose_old_workspace_was_left_goes_to_the_one_in_view_there() {
        let (mut wm, platform) = two_screens();
        plays_on_the_other_screen(&mut wm, &platform);
        sends(&mut wm, WindowEventKind::Foreground, 2);
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        give_back_after_fullscreen(&mut wm, &platform, Hwnd(1));
        settle_retiles(&mut wm);
        assert_eq!(wm.core.locate_window(WindowId(1)), Some((0, 1)));
        assert!(!wm.we_hid(Hwnd(1)));
        assert_the_screen_agrees(&wm);
    }

    #[test]
    fn a_tile_that_went_fullscreen_elsewhere_during_a_pause_follows_after_it() {
        let (mut wm, platform) = two_screens();
        wm.handle_command(Command::TogglePause);
        plays_on_the_other_screen(&mut wm, &platform);
        assert_eq!(screen_of(&wm, 1), Some(0));
        wm.handle_command(Command::TogglePause);
        assert_eq!(screen_of(&wm, 1), Some(1));

        wm.handle_command(Command::TogglePause);
        give_back_after_fullscreen(&mut wm, &platform, Hwnd(1));
        assert_eq!(screen_of(&wm, 1), Some(1));
        wm.handle_command(Command::TogglePause);
        assert_eq!(wm.core.locate_window(WindowId(1)), Some((0, 0)));
    }

    #[test]
    fn a_tile_minimized_out_of_its_fullscreen_elsewhere_still_goes_back() {
        let (mut wm, platform) = two_screens();
        plays_on_the_other_screen(&mut wm, &platform);
        change(&platform, 1, |w| w.minimized = true);
        wm.unmanage(Hwnd(1), "minimized");
        assert_eq!(screen_of(&wm, 1), None);
        change(&platform, 1, |w| w.minimized = false);
        let back = platform.window_info(Hwnd(1)).unwrap();
        wm.manage(&back);
        assert_eq!(screen_of(&wm, 1), Some(1));
        assert!(
            wm.is_floating(WindowId(1)),
            "the tiles there keep their places"
        );
        give_back_after_fullscreen(&mut wm, &platform, Hwnd(1));
        settle_retiles(&mut wm);
        assert_eq!(screen_of(&wm, 1), Some(0));
    }

    #[test]
    fn a_tile_whose_old_screen_is_gone_becomes_a_tile_where_it_is() {
        for gone in [false, true] {
            let (mut wm, platform) = two_screens();
            plays_on_the_other_screen(&mut wm, &platform);
            // The other screen stays, and the old one goes or gets a new handle.
            let renewed = MonitorInfo {
                id: MonitorId(7),
                ..main_screen()
            };
            platform.set_monitors(if gone {
                vec![portrait_screen()]
            } else {
                vec![renewed, portrait_screen()]
            });
            wm.on_monitor_event(MonitorEventKind::DisplayChange);
            give_back_after_fullscreen(&mut wm, &platform, Hwnd(1));
            settle_retiles(&mut wm);
            assert_eq!(screen_of(&wm, 1), Some(0), "gone: {gone}");
            assert!(!wm.is_floating(WindowId(1)), "gone: {gone}");
            assert_the_screen_agrees(&wm);
        }
    }

    #[test]
    fn a_tile_that_goes_fullscreen_on_its_own_screen_keeps_its_tile() {
        let (mut wm, platform) = two_screens();
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        sends(&mut wm, WindowEventKind::LocationChange, 1);
        assert_eq!(wm.core.locate_window(WindowId(1)), Some((0, 0)));
        assert!(!wm.is_floating(WindowId(1)) && wm.homes.is_empty());
    }

    #[test]
    fn a_tile_that_goes_back_behind_a_monocle_leaves_the_keyboard_in_view() {
        let (mut wm, platform) = two_screens();
        plays_on_the_other_screen(&mut wm, &platform);
        sends(&mut wm, WindowEventKind::Foreground, 2);
        wm.handle_command(Command::ToggleMonocle);
        sends(&mut wm, WindowEventKind::Foreground, 1);
        give_back_after_fullscreen(&mut wm, &platform, Hwnd(1));
        settle_retiles(&mut wm);
        assert_eq!(screen_of(&wm, 1), Some(0));
        assert!(!wm.we_hid(Hwnd(1)), "the window in front is hidden");
        assert_the_screen_agrees(&wm);
    }

    #[test]
    fn a_tile_goes_back_to_the_size_the_user_gave_it() {
        let (mut wm, platform) = two_screens();
        wm.handle_command(Command::ResizeAxis {
            axis: mochi_client::Axis::Horizontal,
            sizing: mochi_client::Sizing::Increase,
        });
        let tiles = |platform: &FakePlatform| [1, 2].map(|w| placed_last(platform, w));
        let before = tiles(&platform);
        assert_ne!(before[0].width(), before[1].width());
        plays_on_the_other_screen(&mut wm, &platform);
        give_back_after_fullscreen(&mut wm, &platform, Hwnd(1));
        settle_retiles(&mut wm);
        assert_eq!(tiles(&platform), before);
    }

    #[test]
    fn a_tile_that_plays_elsewhere_behind_the_user_leaves_the_focus() {
        let (mut wm, platform) = manager_on_focused_on(
            vec![
                window(2, "Editor"),
                window(1, "Player"),
                window_on_portrait(3, "Portrait"),
            ],
            vec![main_screen(), portrait_screen()],
            Hwnd(2),
        );
        platform.focused.lock().unwrap().clear();
        plays_on_the_other_screen(&mut wm, &platform);
        assert_eq!(wm.core.focused_window_id(), Some(WindowId(2)));
        wm.handle_command(Command::ToggleMonocle);
        platform.focused.lock().unwrap().clear();
        give_back_after_fullscreen(&mut wm, &platform, Hwnd(1));
        settle_retiles(&mut wm);
        assert_eq!(wm.core.locate_window(WindowId(1)), Some((0, 0)));
        assert_eq!(wm.core.focused_window_id(), Some(WindowId(2)));
        assert!(wm.we_hid(Hwnd(1)), "the monocle of the user stays");
        assert_eq!(platform.focused.lock().unwrap().clone(), []);
        assert_the_screen_agrees(&wm);
    }

    #[test]
    fn a_maximized_tile_that_plays_elsewhere_goes_back_to_its_tile() {
        let (mut wm, platform) = two_screens();
        wm.handle_command(Command::ToggleMaximize);
        assert!(wm.we_hid(Hwnd(2)));
        plays_on_the_other_screen(&mut wm, &platform);
        assert!(!wm.we_hid(Hwnd(2)));
        give_back_after_fullscreen(&mut wm, &platform, Hwnd(1));
        settle_retiles(&mut wm);
        assert_eq!(
            wm.core
                .workspace(0, 0)
                .unwrap()
                .container_idx_for_window(WindowId(1)),
            Some(0)
        );
        assert_the_screen_agrees(&wm);
    }

    #[test]
    fn a_tile_goes_home_when_it_goes_on_fullscreen_there() {
        let (mut wm, platform) = two_screens();
        plays_on_the_other_screen(&mut wm, &platform);
        change(&platform, 1, |w| w.monitor = Some(MonitorId(1)));
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        sends(&mut wm, WindowEventKind::LocationChange, 1);
        assert_eq!(wm.core.locate_window(WindowId(1)), Some((0, 0)));
        assert!(!wm.is_floating(WindowId(1)) && wm.homes.is_empty());
        assert_eq!(wm.fullscreen.get(&Hwnd(1)), Some(&0));
    }

    #[test]
    fn a_tile_that_comes_back_behind_the_user_takes_no_focus_there() {
        let (mut wm, platform) = manager_on_focused_on(
            vec![
                window(2, "Editor"),
                window(1, "Player"),
                window(4, "Notes"),
                window_on_portrait(3, "Portrait"),
            ],
            vec![main_screen(), portrait_screen()],
            Hwnd(2),
        );
        plays_on_the_other_screen(&mut wm, &platform);
        give_back_after_fullscreen(&mut wm, &platform, Hwnd(1));
        settle_retiles(&mut wm);
        assert_eq!(wm.core.locate_window(WindowId(1)), Some((0, 0)));
        assert_eq!(wm.core.focused_window_id(), Some(WindowId(2)));
    }

    #[test]
    fn a_tile_whose_borrowed_screen_goes_is_home_again() {
        let (mut wm, platform) = two_screens();
        plays_on_the_other_screen(&mut wm, &platform);
        // Windows moves it to the screen that stays, still fullscreen.
        change(&platform, 1, |w| w.monitor = Some(MonitorId(1)));
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        platform.set_monitors(vec![main_screen()]);
        wm.on_monitor_event(MonitorEventKind::DisplayChange);
        assert!(!wm.is_floating(WindowId(1)) && wm.homes.is_empty());
        assert_eq!(wm.fullscreen.get(&Hwnd(1)), Some(&0));
    }

    #[test]
    fn a_floating_game_moved_by_a_display_change_belongs_to_the_screen_it_covers() {
        let game = WindowInfo {
            class: "GameWindow".into(),
            ..window(1, "Game")
        };
        let (mut wm, platform) = manager_on(
            vec![game, window(2, "Editor")],
            vec![main_screen(), portrait_screen()],
        );
        wm.handle_command(Command::ToggleFloat);
        assert!(wm.is_floating(WindowId(1)));
        change(&platform, 1, |w| w.monitor = Some(MonitorId(2)));
        goes_fullscreen(&platform, Hwnd(1), portrait_screen().size);
        // No move is reported for it, only that the displays changed.
        wm.follow_fullscreen(Hwnd(1));
        assert_eq!(screen_of(&wm, 1), Some(1));
        assert!(wm.is_floating(WindowId(1)) && wm.homes.is_empty());
        assert_the_screen_agrees(&wm);
    }

    #[test]
    fn a_game_moved_off_a_screen_that_went_lays_nothing_out_there() {
        // Windows moves the game first and says that the displays changed after.
        let (mut wm, platform) = manager_on(
            vec![
                window_on_portrait(1, "Game"),
                window_on_portrait(2, "Chat"),
                window(3, "Editor"),
            ],
            vec![main_screen(), portrait_screen()],
        );
        platform.clear_history();
        platform.set_monitors(vec![main_screen()]);
        change(&platform, 1, |w| w.monitor = Some(MonitorId(1)));
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        sends(&mut wm, WindowEventKind::LocationChange, 1);
        assert_eq!(
            platform.rect_of(Hwnd(2)),
            None,
            "placed on the screen that is gone"
        );
        wm.on_monitor_event(MonitorEventKind::DisplayChange);
        settle_retiles(&mut wm);
        let chat = platform
            .rect_of(Hwnd(2))
            .expect("still on the screen that is gone");
        assert!(main_screen().size.intersects(&chat));
        assert_the_screen_agrees(&wm);
    }

    #[test]
    fn a_hidden_game_that_changed_screens_follows_once_it_is_in_front() {
        let (mut wm, platform) = two_screens();
        wm.handle_command(Command::FocusMonitor { index: 0 });
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        assert!(wm.we_hid(Hwnd(1)));
        plays_on_the_other_screen(&mut wm, &platform);
        assert!(wm.we_hid(Hwnd(1)), "it is not brought up");
        assert_eq!(wm.core.locate_window(WindowId(1)), Some((0, 0)));
        sends(&mut wm, WindowEventKind::Foreground, 1);
        assert!(!wm.we_hid(Hwnd(1)));
        assert_eq!(screen_of(&wm, 1), Some(1));
        assert_the_screen_agrees(&wm);
    }

    #[test]
    fn a_tile_that_plays_elsewhere_behind_the_user_follows_after_a_pause_too() {
        let (mut wm, platform) = manager_on_focused_on(
            vec![
                window(2, "Editor"),
                window(1, "Player"),
                window_on_portrait(3, "Portrait"),
            ],
            vec![main_screen(), portrait_screen()],
            Hwnd(2),
        );
        wm.handle_command(Command::TogglePause);
        plays_on_the_other_screen(&mut wm, &platform);
        wm.handle_command(Command::TogglePause);
        assert_eq!(screen_of(&wm, 1), Some(1));
        assert_eq!(wm.core.focused_window_id(), Some(WindowId(2)));
        assert_the_screen_agrees(&wm);
    }

    #[test]
    fn a_window_over_both_screens_stays_with_its_own() {
        let (mut wm, platform) = two_screens();
        for (window, own) in [(1, 0), (3, 1)] {
            goes_fullscreen(&platform, Hwnd(window), Rect::new(0, 0, 4920, 2160));
            for _ in 0..2 {
                sends(&mut wm, WindowEventKind::LocationChange, window);
                assert_eq!(wm.core.locate_window(WindowId(window)), Some((own, 0)));
                assert_eq!(wm.fullscreen.get(&Hwnd(window)), Some(&own));
            }
        }
        assert!(wm.homes.is_empty());
    }

    // --- games and what Mochi does around them ---------------------------

    fn smaller_main_screen() -> MonitorInfo {
        MonitorInfo {
            size: Rect::new(0, 0, 1920, 1080),
            work_area: Rect::new(0, 0, 1920, 1032),
            ..main_screen()
        }
    }

    #[test]
    fn a_game_that_sets_a_larger_resolution_is_not_pulled_into_a_tile() {
        for follows in [true, false] {
            let (mut wm, platform) = manager_on(
                vec![
                    window(1, "Game"),
                    window(2, "Editor"),
                    window_on_portrait(3, "Chat"),
                ],
                vec![smaller_main_screen(), portrait_screen()],
            );
            goes_fullscreen(&platform, Hwnd(1), smaller_main_screen().size);
            sends(&mut wm, WindowEventKind::LocationChange, 1);
            assert!(wm.fullscreen.contains_key(&Hwnd(1)));
            platform.set_monitors(vec![main_screen(), portrait_screen()]);
            platform.clear_history();
            wm.on_monitor_event(MonitorEventKind::DisplayChange);
            assert_eq!(platform.rect_of(Hwnd(1)), None, "pulled into a tile");
            assert!(
                platform.rect_of(Hwnd(3)).is_some(),
                "the other screen waits for nothing"
            );
            if follows {
                goes_fullscreen(&platform, Hwnd(1), main_screen().size);
                sends(&mut wm, WindowEventKind::LocationChange, 1);
            }
            settle_retiles(&mut wm);
            // One that stays small has left its full screen, and gets its tile.
            assert_eq!(platform.rect_of(Hwnd(1)).is_none(), follows);
        }
    }

    #[test]
    fn a_game_that_was_resized_before_the_display_change_still_holds_its_screen() {
        let (mut wm, platform) = manager(vec![window(1, "Game"), window(2, "Editor")]);
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        sends(&mut wm, WindowEventKind::LocationChange, 1);
        goes_fullscreen(&platform, Hwnd(1), smaller_main_screen().size);
        sends(&mut wm, WindowEventKind::LocationChange, 1);
        assert!(!wm.fullscreen.contains_key(&Hwnd(1)));
        platform.set_monitors(vec![smaller_main_screen()]);
        platform.clear_history();
        wm.on_monitor_event(MonitorEventKind::DisplayChange);
        settle_retiles(&mut wm);
        assert_eq!(wm.fullscreen.get(&Hwnd(1)), Some(&0));
        assert_eq!(platform.rect_of(Hwnd(1)), None);
    }

    #[test]
    fn a_tile_larger_than_the_new_screen_has_not_gone_fullscreen() {
        let (mut wm, platform) = manager(vec![window(1, "Frameless")]);
        // Where Mochi put it on the larger screen, with no padding.
        goes_fullscreen(&platform, Hwnd(1), Rect::new(0, 0, 3840, 2112));
        platform.set_monitors(vec![smaller_main_screen()]);
        platform.clear_history();
        wm.on_monitor_event(MonitorEventKind::DisplayChange);
        assert!(wm.fullscreen.is_empty());
        assert!(platform.rect_of(Hwnd(1)).is_some());
    }

    #[test]
    fn a_game_that_opens_during_a_pause_floats_after_it() {
        // Fullscreen as it opens, or straight after, or before and after.
        for late in [false, true] {
            let (mut wm, platform) = manager(vec![window(1, "Editor")]);
            wm.handle_command(Command::TogglePause);
            platform.windows.lock().unwrap().push(window(2, "Game"));
            if late {
                sends(&mut wm, WindowEventKind::Created, 2);
            }
            goes_fullscreen(&platform, Hwnd(2), main_screen().size);
            let kind = if late {
                WindowEventKind::LocationChange
            } else {
                WindowEventKind::Created
            };
            sends(&mut wm, kind, 2);
            // The pause goes on for longer than a game takes to start.
            for at in wm.appeared.values_mut() {
                *at = at.checked_sub(DISPLAY_SETTLE * 2).unwrap();
            }
            wm.handle_command(Command::TogglePause);
            assert!(wm.fullscreen.contains_key(&Hwnd(2)));
            give_back_after_fullscreen(&mut wm, &platform, Hwnd(2));
            assert_eq!(platform.rect_of(Hwnd(2)), None, "tiled, late: {late}");
            assert!(wm.is_floating(WindowId(2)));
        }
    }

    #[test]
    fn a_game_that_goes_fullscreen_as_a_pause_begins_floats_after_it() {
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);
        platform.windows.lock().unwrap().push(window(2, "Game"));
        sends(&mut wm, WindowEventKind::Created, 2);
        wm.handle_command(Command::TogglePause);
        goes_fullscreen(&platform, Hwnd(2), main_screen().size);
        sends(&mut wm, WindowEventKind::LocationChange, 2);
        // It is out of its full screen again before the pause ends.
        leaves_fullscreen(&platform, Hwnd(2));
        sends(&mut wm, WindowEventKind::LocationChange, 2);
        wm.handle_command(Command::TogglePause);
        assert!(wm.is_floating(WindowId(2)));
    }

    #[test]
    fn a_window_from_before_the_pause_is_no_game_for_a_video_in_it() {
        let (mut wm, platform) = manager(vec![window(1, "Browser"), window(2, "Editor")]);
        wm.handle_command(Command::TogglePause);
        change(&platform, 1, |w| w.minimized = true);
        sends(&mut wm, WindowEventKind::MinimizeStart, 1);
        change(&platform, 1, |w| w.minimized = false);
        sends(&mut wm, WindowEventKind::MinimizeEnd, 1);
        sends(&mut wm, WindowEventKind::Foreground, 1);
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        sends(&mut wm, WindowEventKind::LocationChange, 1);
        wm.handle_command(Command::TogglePause);
        give_back_after_fullscreen(&mut wm, &platform, Hwnd(1));
        assert!(!wm.is_floating(WindowId(1)));
        assert!(platform.rect_of(Hwnd(1)).is_some());
    }

    #[test]
    fn a_window_a_rule_keeps_tiled_is_no_game_after_a_pause_either() {
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);
        wm.core
            .rules
            .fullscreen_passthrough_ignore_rules
            .push(titled("Slides"));
        wm.handle_command(Command::TogglePause);
        platform.windows.lock().unwrap().push(window(2, "Slides"));
        goes_fullscreen(&platform, Hwnd(2), main_screen().size);
        sends(&mut wm, WindowEventKind::Created, 2);
        wm.handle_command(Command::TogglePause);
        assert!(!wm.is_floating(WindowId(2)));
        assert!(platform.rect_of(Hwnd(2)).is_some());
    }

    #[test]
    fn an_animation_does_not_drag_a_game_out_of_its_fullscreen() {
        let (mut wm, platform) = manager(vec![window(1, "Editor")]);
        wm.handle_command(Command::AnimationDuration { duration: 400 });
        wm.handle_command(Command::Animation {
            state: mochi_client::BooleanState::Enable,
        });
        platform.windows.lock().unwrap().push(window(2, "Game"));
        sends(&mut wm, WindowEventKind::Created, 2);
        std::thread::sleep(std::time::Duration::from_millis(100));
        goes_fullscreen(&platform, Hwnd(2), main_screen().size);
        sends(&mut wm, WindowEventKind::LocationChange, 2);
        assert!(wm.fullscreen.contains_key(&Hwnd(2)));
        assert!(!wm.visuals.is_moving(Hwnd(2)));
        // The frame that is under way may still come.
        std::thread::sleep(std::time::Duration::from_millis(50));
        platform.clear_history();
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert_eq!(platform.rect_of(Hwnd(2)), None);
    }

    #[test]
    fn a_tile_on_no_screen_is_placed_behind_the_game_and_the_others_are_not() {
        let (mut wm, platform) = manager_on(
            vec![
                window_on_portrait(1, "Game"),
                window(2, "Editor"),
                window_on_portrait(3, "Chat"),
            ],
            vec![main_screen(), portrait_screen()],
        );
        let gone = portrait_screen().size;
        change(&platform, 2, |w| w.rect = Rect::new(30, 30, 1900, 2000));
        change(&platform, 3, |w| w.rect = gone);
        // The screen of the game goes, and it covers the one that stays.
        platform.set_monitors(vec![main_screen()]);
        change(&platform, 1, |w| w.monitor = Some(MonitorId(1)));
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        platform.clear_history();
        wm.on_monitor_event(MonitorEventKind::DisplayChange);
        settle_retiles(&mut wm);
        assert_eq!(wm.fullscreen.get(&Hwnd(1)), Some(&0));
        let chat = platform.rect_of(Hwnd(3)).expect("out of reach");
        assert!(main_screen().size.intersects(&chat));
        assert_eq!(platform.rect_of(Hwnd(1)), None);
        assert_eq!(platform.rect_of(Hwnd(2)), None);
    }

    #[test]
    fn a_tile_floated_by_hand_while_it_is_away_stays_floating() {
        for presses in [1, 2] {
            let (mut wm, platform) = two_screens();
            plays_on_the_other_screen(&mut wm, &platform);
            sends(&mut wm, WindowEventKind::Foreground, 1);
            for _ in 0..presses {
                wm.handle_command(Command::ToggleFloat);
            }
            leaves_fullscreen(&platform, Hwnd(1));
            sends(&mut wm, WindowEventKind::LocationChange, 1);
            settle_retiles(&mut wm);
            // Once makes it a tile there, which goes home like any other.
            assert_eq!(wm.is_floating(WindowId(1)), presses == 2);
            assert_eq!(screen_of(&wm, 1), Some(if presses == 2 { 1 } else { 0 }));
            assert!(wm.homes.is_empty());
        }
    }

    #[test]
    fn a_tile_goes_back_to_its_place_in_the_stack() {
        let (mut wm, platform) = manager_on(
            vec![
                window(2, "Editor"),
                window(1, "Player"),
                window(4, "Notes"),
                window_on_portrait(3, "Portrait"),
            ],
            vec![main_screen(), portrait_screen()],
        );
        wm.handle_command(Command::FocusMonitor { index: 0 });
        wm.handle_command(Command::StackAll);
        takes_the_keyboard(&mut wm, &platform, 1);
        let stack = |wm: &WindowManager| {
            let workspace = wm.core.workspace(0, 0).unwrap();
            assert_eq!(workspace.containers().len(), 1);
            workspace.all_window_ids().collect::<Vec<_>>()
        };
        let before = stack(&wm);
        plays_on_the_other_screen(&mut wm, &platform);
        assert_eq!(stack(&wm).len(), 2);
        give_back_after_fullscreen(&mut wm, &platform, Hwnd(1));
        settle_retiles(&mut wm);
        assert_eq!(stack(&wm), before);
    }

    #[test]
    fn two_tiles_away_at_once_come_back_in_their_order_and_size() {
        for (stacked, leave, back) in [
            (false, [1, 2], [1, 2]),
            (false, [1, 2], [2, 1]),
            (false, [2, 1], [1, 2]),
            (false, [2, 1], [2, 1]),
            (true, [1, 2], [1, 2]),
            (true, [2, 1], [1, 2]),
        ] {
            let (mut wm, platform) = manager_on(
                vec![
                    window(1, "Player"),
                    window(2, "Editor"),
                    window(4, "Notes"),
                    window_on_portrait(3, "Portrait"),
                ],
                vec![main_screen(), portrait_screen()],
            );
            wm.handle_command(Command::FocusMonitor { index: 0 });
            if stacked {
                wm.handle_command(Command::StackAll);
            } else {
                let sized = Some(Rect::new(0, 0, 100, 0));
                let workspace = wm.core.workspace_mut(0, 0).unwrap();
                workspace.set_resize_dimension(0, sized);
            }
            let row = |wm: &WindowManager| {
                let workspace = wm.core.workspace(0, 0).unwrap();
                let stacks = workspace.containers().iter().enumerate();
                stacks
                    .map(|(idx, stack)| {
                        let ids = stack.window_ids().collect::<Vec<_>>();
                        (ids, workspace.resize_dimension(idx))
                    })
                    .collect::<Vec<_>>()
            };
            let before = row(&wm);
            for hwnd in leave {
                // Hidden behind its stack it could not go anywhere.
                takes_the_keyboard(&mut wm, &platform, hwnd);
                change(&platform, hwnd, |w| w.monitor = Some(MonitorId(2)));
                goes_fullscreen(&platform, Hwnd(hwnd), portrait_screen().size);
                sends(&mut wm, WindowEventKind::LocationChange, hwnd);
                assert_eq!(screen_of(&wm, hwnd), Some(1), "{stacked} {leave:?} {hwnd}");
            }
            for hwnd in back {
                leaves_fullscreen(&platform, Hwnd(hwnd));
                sends(&mut wm, WindowEventKind::LocationChange, hwnd);
            }
            settle_retiles(&mut wm);
            assert_eq!(row(&wm), before, "{stacked} {leave:?} {back:?}");
            assert!(wm.homes.is_empty());
        }
    }

    fn hides_itself(wm: &mut WindowManager, platform: &FakePlatform, hwnd: isize) {
        change(platform, hwnd, |w| w.visible = false);
        sends(wm, WindowEventKind::Hidden, hwnd);
    }

    #[test]
    fn a_scratchpad_whose_program_hid_its_window_is_started_again() {
        // Closed to the tray in view, and after its key had put it away.
        for away in [false, true] {
            let (mut wm, platform) = scratch_manager(vec![
                process_window(1, "Editor", 10),
                process_window(2, "scratch", 20),
            ]);
            toggle(&mut wm);
            if away {
                toggle(&mut wm);
                assert!(wm.we_hid(Hwnd(2)));
            }
            hides_itself(&mut wm, &platform, 2);

            assert_eq!(toggle(&mut wm), Response::Ok);
            assert_eq!(*wm.launched.lock().unwrap(), [SCRATCH_COMMAND]);
            assert!(!wm.we_hid(Hwnd(2)), "nothing would lift it again");
            assert_eq!(toggle(&mut wm), Response::Ok);
            assert_eq!(wm.launched.lock().unwrap().len(), 1, "started twice");

            // The program that still runs shows the window it had.
            change(&platform, 2, |w| w.visible = true);
            sends(&mut wm, WindowEventKind::Shown, 2);
            assert_eq!(wm.scratchpad_holding(Hwnd(2)), Some(0));
            assert!(platform.is_on_screen(Hwnd(2)), "away: {away}");
            assert_eq!(platform.focused.lock().unwrap().last(), Some(&Hwnd(2)));
        }
    }

    #[test]
    fn a_scratchpad_without_a_command_shows_the_window_its_program_hid() {
        let (mut wm, platform) = scratch_manager(vec![
            process_window(1, "Editor", 10),
            process_window(2, "scratch", 20),
        ]);
        wm.scratchpads[0].config.command = None;
        toggle(&mut wm);
        hides_itself(&mut wm, &platform, 2);
        assert_eq!(toggle(&mut wm), Response::Ok);
        assert!(platform.is_on_screen(Hwnd(2)));
        assert_eq!(platform.focused.lock().unwrap().last(), Some(&Hwnd(2)));
    }

    #[test]
    fn a_scratchpad_mochi_hid_is_never_started_again() {
        for behaviour in [
            HidingBehaviour::Cloak,
            HidingBehaviour::Hide,
            HidingBehaviour::Minimize,
        ] {
            let (mut wm, platform) = scratch_manager(vec![
                process_window(1, "Editor", 10),
                process_window(2, "scratch", 20),
            ]);
            wm.core.window_hiding_behaviour = behaviour;
            for _ in 0..3 {
                assert_eq!(toggle(&mut wm), Response::Ok);
                // A shell changes its title, and the rule fits no more.
                change(&platform, 2, |w| w.title = "vim".into());
            }
            assert!(wm.launched.lock().unwrap().is_empty(), "{behaviour:?}");
            assert!(platform.is_on_screen(Hwnd(2)), "{behaviour:?}");
        }
    }

    #[test]
    fn a_toast_that_comes_and_goes_under_the_pointer_moves_no_focus() {
        let platform = Arc::new(FakePlatform::new(vec![window(1, "A"), window(2, "B")]));
        let (tx, rx) = std::sync::mpsc::channel();
        let under = |hwnd| *platform.under_pointer.lock().unwrap() = Some(Hwnd(hwnd));
        let reported = || {
            std::thread::sleep(crate::events::mouse::POLL_INTERVAL * 4);
            rx.try_iter()
                .filter_map(|event| match event {
                    Event::MouseFocus { hwnd } => Some(hwnd.0),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        under(1);
        let seen: Arc<dyn Platform> = Arc::clone(&platform) as _;
        let mut tracker = crate::events::mouse::MouseTracker::start(tx, seen, true).unwrap();
        assert_eq!(reported(), [1]);
        under(9);
        assert_eq!(reported(), [0isize; 0], "the toast");
        under(1);
        assert_eq!(reported(), [0isize; 0], "the window below it");
        under(2);
        assert_eq!(reported(), [0isize; 0], "another workspace");
        *platform.cursor.lock().unwrap() = (1, 0);
        assert_eq!(reported(), [2], "the first move there");
        tracker.stop();
    }

    #[test]
    fn a_redraw_does_not_bring_back_a_window_put_away_since() {
        for behaviour in [
            HidingBehaviour::Cloak,
            HidingBehaviour::Hide,
            HidingBehaviour::Minimize,
        ] {
            let (mut wm, platform) = manager(vec![window(1, "Browser")]);
            wm.core.window_hiding_behaviour = behaviour;
            change(&platform, 1, |w| w.class = "Chrome_WidgetWin_1".into());
            let seen = |platform: &FakePlatform| {
                platform.is_on_screen(Hwnd(1)) && !platform.is_minimized(Hwnd(1))
            };
            wm.redraw_after_display_change();
            assert!(!seen(&platform), "{behaviour:?}: nothing was redrawn");
            wm.handle_command(Command::FocusWorkspace { index: 1 });
            let batch = wm.next_redraw;
            wm.on_redraw(Redraw::Restore(batch));
            if behaviour == HidingBehaviour::Cloak {
                // No uncloak restores it later.
                assert!(!platform.is_minimized(Hwnd(1)));
            } else {
                assert!(!seen(&platform), "{behaviour:?}: over the other workspace");
            }
            wm.handle_command(Command::FocusWorkspace { index: 0 });
            assert!(seen(&platform), "{behaviour:?}: did not come back");
            assert!(!wm.minimized.contains(&Hwnd(1)));
        }
    }

    #[test]
    fn a_window_brought_back_in_a_pause_is_put_away_after_it_or_followed() {
        for behaviour in [HidingBehaviour::Minimize, HidingBehaviour::Hide] {
            for in_front in [false, true] {
                let (mut wm, platform) =
                    manager_focused_on(vec![window(1, "One"), window(2, "Two")], Hwnd(1));
                wm.core.window_hiding_behaviour = behaviour;
                wm.handle_command(Command::FocusWorkspace { index: 1 });
                if behaviour == HidingBehaviour::Minimize {
                    sends(&mut wm, WindowEventKind::MinimizeStart, 1);
                    sends(&mut wm, WindowEventKind::MinimizeStart, 2);
                }
                wm.handle_command(Command::TogglePause);
                platform.show(Hwnd(1), ShowState::Restore).unwrap();
                sends(&mut wm, WindowEventKind::MinimizeEnd, 1);
                if in_front {
                    sends(&mut wm, WindowEventKind::Foreground, 1);
                }
                wm.handle_command(Command::TogglePause);
                let shows = platform.is_on_screen(Hwnd(1)) && !platform.is_minimized(Hwnd(1));
                let visible = wm.core.visible_window_ids().contains(&WindowId(1));
                assert_eq!(shows, visible, "{behaviour:?}, in front: {in_front}");
                assert_eq!(visible, in_front, "{behaviour:?}");
            }
        }
    }

    #[test]
    fn a_window_hidden_in_a_redraw_and_slow_to_come_back_keeps_its_place() {
        let (mut wm, platform) = three_with_the_last_in_front();
        let before = tile_order(&wm);
        wm.core.window_hiding_behaviour = HidingBehaviour::Hide;
        wm.start_redraw(vec![Hwnd(2)]);
        report(&mut wm, WindowEventKind::MinimizeStart, 2);
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        wm.finish_redraw(wm.next_redraw);
        assert!(!platform.is_on_screen(Hwnd(2)));
        // Shown again, and minimized until its program gets to the restore.
        platform.stays_hidden.lock().unwrap().push(Hwnd(2));
        set(&platform, 2, |w| w.visible = true);
        wm.handle_command(Command::FocusWorkspace { index: 0 });
        report(&mut wm, WindowEventKind::Foreground, 3);
        assert_eq!(tile_order(&wm), before, "taken for the user's minimize");
        set(&platform, 2, |w| w.minimized = false);
        report(&mut wm, WindowEventKind::MinimizeEnd, 2);
        assert_eq!(tile_order(&wm), before);
        assert!(!wm.we_hid(Hwnd(2)));
    }

    #[test]
    fn a_window_restored_behind_a_game_is_not_left_on_a_screen_that_went() {
        let mut mail = window_on_portrait(3, "Mail");
        mail.minimized = true;
        let (mut wm, platform) = manager_on(
            vec![window(1, "Game"), window(2, "Editor"), mail],
            vec![main_screen(), portrait_screen()],
        );
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        sends(&mut wm, WindowEventKind::LocationChange, 1);
        platform.set_monitors(vec![main_screen()]);
        wm.on_monitor_event(MonitorEventKind::DisplayChange);
        settle_retiles(&mut wm);
        platform.clear_history();

        change(&platform, 3, |w| w.minimized = false);
        sends(&mut wm, WindowEventKind::MinimizeEnd, 3);
        settle_retiles(&mut wm);
        assert!(wm.is_frozen(0));
        let mail = platform.rect_of(Hwnd(3)).expect("out of reach");
        assert!(main_screen().size.intersects(&mail));
        assert_eq!(platform.rect_of(Hwnd(1)), None, "the game was moved");
        assert_eq!(platform.rect_of(Hwnd(2)), None);
    }

    /// Brings a window to the front of the made-up desktop, and says so.
    fn takes_the_keyboard(wm: &mut WindowManager, platform: &FakePlatform, hwnd: isize) {
        in_front(platform, hwnd);
        sends(wm, WindowEventKind::Foreground, hwnd);
    }

    fn in_front(platform: &FakePlatform, hwnd: isize) {
        let mut windows = platform.windows.lock().unwrap();
        let at = windows.iter().position(|w| w.hwnd == Hwnd(hwnd)).unwrap();
        let window = windows.remove(at);
        windows.insert(0, window);
    }

    #[test]
    fn a_game_the_user_maximized_by_command_stays_maximized() {
        let (mut wm, platform) = manager(vec![window(2, "Editor")]);
        platform
            .windows
            .lock()
            .unwrap()
            .insert(0, window(1, "Game"));
        goes_fullscreen(&platform, Hwnd(1), main_screen().size);
        sends(&mut wm, WindowEventKind::Created, 1);
        assert!(wm.is_floating(WindowId(1)));
        leaves_fullscreen(&platform, Hwnd(1));
        sends(&mut wm, WindowEventKind::LocationChange, 1);
        settle_retiles(&mut wm);
        takes_the_keyboard(&mut wm, &platform, 1);
        wm.handle_command(Command::ToggleMaximize);
        let maximized = |wm: &WindowManager| {
            let workspace = wm.core.workspace(0, 0).unwrap();
            workspace.maximized_window().map(|w| w.id) == Some(WindowId(1))
        };
        assert!(maximized(&wm));
        wm.handle_command(Command::TogglePause);
        wm.handle_command(Command::TogglePause);
        assert!(maximized(&wm), "lost to a pause");
        wm.on_monitor_event(MonitorEventKind::DisplayChange);
        settle_retiles(&mut wm);
        assert!(maximized(&wm), "lost to a display change");
    }

    #[test]
    fn a_window_older_than_the_pause_is_no_game_for_a_video_in_it() {
        for minimized in [true, false] {
            let mut browser = window(1, "Browser");
            browser.minimized = minimized;
            // Not taken in before the pause, for one reason or the other.
            browser.cloaked = !minimized;
            let (mut wm, platform) = manager(vec![browser, window(2, "Editor")]);
            assert!(!wm.core.is_managed(WindowId(1)));
            wm.handle_command(Command::TogglePause);
            change(&platform, 1, |w| {
                w.minimized = false;
                w.cloaked = false;
            });
            let kind = if minimized {
                WindowEventKind::MinimizeEnd
            } else {
                WindowEventKind::Uncloaked
            };
            sends(&mut wm, kind, 1);
            sends(&mut wm, WindowEventKind::Foreground, 1);
            sends(&mut wm, WindowEventKind::LocationChange, 1);
            goes_fullscreen(&platform, Hwnd(1), main_screen().size);
            sends(&mut wm, WindowEventKind::LocationChange, 1);
            leaves_fullscreen(&platform, Hwnd(1));
            sends(&mut wm, WindowEventKind::LocationChange, 1);
            wm.handle_command(Command::TogglePause);
            settle_retiles(&mut wm);
            assert!(wm.core.is_managed(WindowId(1)));
            assert!(!wm.is_floating(WindowId(1)), "minimized: {minimized}");
        }
    }

    #[test]
    fn a_window_that_lost_the_keyboard_again_calls_no_workspace_back() {
        let (mut wm, platform) = manager_focused_on(
            vec![
                process_window(1, "Editor", 10),
                process_window(2, "Mail", 20),
            ],
            Hwnd(1),
        );
        wm.handle_command(Command::MoveToWorkspace { index: 1 });
        wm.handle_command(Command::FocusWorkspace { index: 0 });
        let elsewhere = if wm.we_hid(Hwnd(1)) { 1 } else { 2 };
        assert!(wm.is_put_away(Hwnd(elsewhere)));
        in_front(&platform, 3 - elsewhere);
        sends(&mut wm, WindowEventKind::Foreground, elsewhere);
        assert!(wm.is_put_away(Hwnd(elsewhere)), "followed old news");
        assert_ne!(wm.foreground, Some(Hwnd(elsewhere)));
        // Two windows of one program are no different.
        change(&platform, 1, |w| w.pid = 10);
        change(&platform, 2, |w| w.pid = 10);
        sends(&mut wm, WindowEventKind::Foreground, elsewhere);
        assert!(wm.is_put_away(Hwnd(elsewhere)), "followed old news");

        // A dialog of its own took the keyboard from it: that is still the user.
        let mut dialog = process_window(9, "Open", 10);
        dialog.style = 0;
        platform.windows.lock().unwrap().insert(0, dialog);
        sends(&mut wm, WindowEventKind::Foreground, elsewhere);
        assert!(!wm.is_put_away(Hwnd(elsewhere)), "left behind its dialog");

        // Nobody in front is no reason to doubt the message.
        wm.handle_command(Command::FocusWorkspace { index: 0 });
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        let elsewhere = if wm.we_hid(Hwnd(1)) { 1 } else { 2 };
        assert!(wm.is_put_away(Hwnd(elsewhere)));
        platform.nobody_in_front.store(true, Ordering::SeqCst);
        sends(&mut wm, WindowEventKind::Foreground, elsewhere);
        assert!(!wm.is_put_away(Hwnd(elsewhere)), "a click was lost");
    }

    #[test]
    fn a_workspace_called_back_by_a_click_is_laid_out_for_the_screen_as_it_is() {
        let (mut wm, platform) = manager_on(vec![], vec![main_screen()]);
        wm.handle_command(Command::FocusWorkspace { index: 2 });
        for hwnd in [1, 2] {
            platform.windows.lock().unwrap().push(window(hwnd, "App"));
            sends(&mut wm, WindowEventKind::Created, hwnd);
        }
        wm.handle_command(Command::FocusWorkspace { index: 0 });
        let mut small = main_screen();
        small.size = Rect::new(0, 0, 1080, 1920);
        small.work_area = small.size;
        platform.set_monitors(vec![small.clone()]);
        wm.on_monitor_event(MonitorEventKind::DisplayChange);
        settle_retiles(&mut wm);
        platform.clear_history();

        takes_the_keyboard(&mut wm, &platform, 1);
        assert_eq!(wm.layout_for(0, 2).len(), 2);
        for (hwnd, tile) in wm.layout_for(0, 2) {
            assert!(small.size.intersects(&tile), "{tile:?}");
            assert_eq!(platform.rect_of(hwnd), Some(tile), "left where it was");
        }

        // One already in view is not laid out again for every click.
        platform.clear_history();
        takes_the_keyboard(&mut wm, &platform, 2);
        assert_eq!(platform.rect_of(Hwnd(2)), None);
    }

    #[test]
    fn a_window_brought_back_and_left_at_once_does_not_stay_over_the_workspace() {
        for behaviour in [HidingBehaviour::Minimize, HidingBehaviour::Hide] {
            let (mut wm, platform) =
                manager_focused_on(vec![window(1, "Editor"), window(2, "Mail")], Hwnd(1));
            wm.core.window_hiding_behaviour = behaviour;
            wm.handle_command(Command::MoveToWorkspace { index: 1 });
            wm.handle_command(Command::FocusWorkspace { index: 0 });
            let away = if wm.we_hid(Hwnd(1)) { 1 } else { 2 };
            sends(&mut wm, WindowEventKind::MinimizeStart, away);
            // Clicked in the taskbar, and the other one before Mochi reads it.
            platform.show(Hwnd(away), ShowState::Restore).unwrap();
            in_front(&platform, 3 - away);
            sends(&mut wm, WindowEventKind::MinimizeEnd, away);
            sends(&mut wm, WindowEventKind::Foreground, away);
            sends(&mut wm, WindowEventKind::Foreground, 3 - away);
            assert!(wm.is_put_away(Hwnd(away)));
            assert!(wm.is_still_hidden(Hwnd(away)), "{behaviour:?}: in view");
            assert!(!wm.we_hid(Hwnd(3 - away)));

            // In a pause nothing moves, and its end sees to it.
            wm.handle_command(Command::TogglePause);
            platform.show(Hwnd(away), ShowState::Restore).unwrap();
            sends(&mut wm, WindowEventKind::Foreground, away);
            assert!(!wm.is_still_hidden(Hwnd(away)), "{behaviour:?}: moved");
            sends(&mut wm, WindowEventKind::Foreground, 3 - away);
            wm.handle_command(Command::TogglePause);
            assert!(wm.is_still_hidden(Hwnd(away)), "{behaviour:?}: left");
        }
    }

    #[test]
    fn a_window_taken_out_of_the_layout_is_not_put_away_for_old_news() {
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Editor"), window(2, "Mail")], Hwnd(1));
        wm.core.window_hiding_behaviour = HidingBehaviour::Minimize;
        wm.handle_command(Command::Unmanage);
        let out = if wm.core.is_managed(WindowId(1)) {
            2
        } else {
            1
        };
        assert!(!wm.core.is_managed(WindowId(out)));
        // Still on record, from a return that has not landed.
        record(&wm.hidden).hide(Hwnd(out), HidingBehaviour::Minimize);
        in_front(&platform, 3 - out);
        platform.clear_history();
        sends(&mut wm, WindowEventKind::Foreground, out);
        assert!(!platform.is_minimized(Hwnd(out)));
        assert!(platform.shows.lock().unwrap().is_empty());
    }

    #[test]
    fn a_window_whose_dialog_is_drawn_by_another_process_is_followed() {
        for behaviour in [
            HidingBehaviour::Cloak,
            HidingBehaviour::Minimize,
            HidingBehaviour::Hide,
        ] {
            let (mut wm, platform) =
                manager_focused_on(vec![window(1, "Editor"), window(2, "Mail")], Hwnd(1));
            wm.core.window_hiding_behaviour = behaviour;
            wm.handle_command(Command::MoveToWorkspace { index: 1 });
            wm.handle_command(Command::FocusWorkspace { index: 0 });
            let away = if wm.is_put_away(Hwnd(1)) { 1 } else { 2 };
            // As the file picker of some apps: only its owner says whose it is.
            let mut picker = window(9, "Open");
            picker.owner = Some(Hwnd(away));
            picker.pid = 4242;
            platform.windows.lock().unwrap().insert(0, picker);
            sends(&mut wm, WindowEventKind::Foreground, away);
            assert!(!wm.is_put_away(Hwnd(away)), "{behaviour:?}: stayed away");
        }
    }

    #[test]
    fn a_cancelled_session_end_tells_a_frozen_program_to_hide_again() {
        for (behaviour, away) in [
            (HidingBehaviour::Hide, ShowState::Hide),
            (HidingBehaviour::Minimize, ShowState::Minimize),
        ] {
            for paused in [false, true] {
                let (mut wm, platform) = one_of_three_freezes();
                wm.core.window_hiding_behaviour = behaviour;
                wm.handle_command(Command::FocusWorkspace { index: 1 });
                if paused {
                    wm.handle_command(Command::TogglePause);
                }
                restore(platform.as_ref(), &wm.hidden());
                // Its hide has run, the show of the session end still waits.
                alters(&platform, 3, |w| match behaviour {
                    HidingBehaviour::Minimize => w.minimized = true,
                    _ => w.visible = false,
                });
                wm.on_event(Event::SessionEndCancelled);
                if paused {
                    wm.handle_command(Command::TogglePause);
                }
                let last = platform
                    .shows
                    .lock()
                    .unwrap()
                    .iter()
                    .rev()
                    .find(|(hwnd, _)| *hwnd == Hwnd(3))
                    .map(|(_, state)| *state);
                assert_eq!(last, Some(away), "{behaviour:?}, paused: {paused}");
                assert!(wm.we_hid(Hwnd(3)));
            }
        }
    }

    #[test]
    fn a_scratchpad_goes_away_again_after_a_session_end_in_a_pause() {
        for (frozen, paused) in [(true, false), (false, true), (true, true)] {
            let (mut wm, platform) = scratch_manager(vec![
                process_window(1, "Editor", 10),
                process_window(2, "scratch", 20),
            ]);
            wm.core.window_hiding_behaviour = HidingBehaviour::Hide;
            toggle(&mut wm);
            toggle(&mut wm);
            assert!(wm.we_hid(Hwnd(2)));
            if frozen {
                platform.freeze(Hwnd(2));
            }
            if paused {
                wm.handle_command(Command::TogglePause);
            }
            restore(platform.as_ref(), &wm.hidden());
            if frozen {
                alters(&platform, 2, |w| w.visible = false);
            }
            wm.on_event(Event::SessionEndCancelled);
            if paused {
                wm.handle_command(Command::TogglePause);
            }
            let last = platform
                .shows
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|(hwnd, _)| *hwnd == Hwnd(2))
                .map(|(_, state)| *state);
            assert_eq!(
                last,
                Some(ShowState::Hide),
                "frozen: {frozen}, paused: {paused}"
            );
        }
    }

    #[test]
    fn a_scratchpad_in_view_stays_there_over_a_pause() {
        let (mut wm, platform) = scratch_manager(vec![
            process_window(1, "Editor", 10),
            process_window(2, "scratch", 20),
        ]);
        wm.set_scratchpads(vec![mochi_core::config::ScratchpadConfig {
            hide_on_focus_loss: Some(false),
            ..scratch_pad()
        }]);
        toggle(&mut wm);
        takes_the_keyboard(&mut wm, &platform, 1);
        assert!(!wm.we_hid(Hwnd(2)));
        wm.handle_command(Command::TogglePause);
        wm.handle_command(Command::TogglePause);
        assert!(!wm.we_hid(Hwnd(2)), "put away for nothing");
    }

    #[test]
    fn a_window_hidden_after_the_session_end_asked_stays_on_the_record() {
        let (mut wm, platform) = scratch_manager(vec![
            process_window(1, "Editor", 10),
            process_window(2, "scratch", 20),
        ]);
        wm.core.window_hiding_behaviour = HidingBehaviour::Hide;
        toggle(&mut wm);
        toggle(&mut wm);
        platform.freeze(Hwnd(2));
        restore(platform.as_ref(), &wm.hidden());
        // Put away once more before the cancel is read, by a call that waits.
        wm.hide_window(Hwnd(2));
        alters(&platform, 2, |w| w.visible = true);
        wm.foreground = Some(Hwnd(2));
        wm.on_event(Event::SessionEndCancelled);
        platform.thaw();
        for _ in 0..3 {
            wm.asked_again = None;
            sends(&mut wm, WindowEventKind::Foreground, 1);
        }
        assert!(wm.we_hid(Hwnd(2)), "nobody knows of it any more");
    }

    #[test]
    fn a_window_that_takes_the_keyboard_behind_a_maximize_or_a_monocle_is_shown() {
        for behaviour in [
            HidingBehaviour::Cloak,
            HidingBehaviour::Hide,
            HidingBehaviour::Minimize,
        ] {
            for cover in [Command::ToggleMaximize, Command::ToggleMonocle] {
                let (mut wm, platform) =
                    manager_focused_on(vec![window(1, "Mail"), window(2, "Browser")], Hwnd(1));
                wm.core.window_hiding_behaviour = behaviour;
                wm.handle_command(cover.clone());
                assert!(wm.we_hid(Hwnd(2)), "{behaviour:?}, {cover:?}");
                // A link in the mail opens in the browser underneath.
                takes_the_keyboard(&mut wm, &platform, 2);
                assert!(
                    !wm.is_put_away(Hwnd(2)),
                    "{behaviour:?}, {cover:?}: the keyboard is in a window nobody sees"
                );
            }
        }
    }

    #[test]
    fn manage_takes_no_minimized_window() {
        let (mut wm, platform) = manager_focused_on(vec![window(1, "Editor")], Hwnd(1));
        wm.handle_command(Command::Minimize);
        alters(&platform, 1, |w| w.minimized = true);
        assert!(!wm.handle_command(Command::Manage).0.is_ok());
        assert!(!wm.core.is_managed(WindowId(1)), "an empty tile is kept");
    }

    /// Where the window was sent last.
    fn sent_to(platform: &FakePlatform, hwnd: isize) -> Rect {
        let history = platform.history.lock().unwrap();
        let last = history.iter().rev().find(|(h, _)| *h == Hwnd(hwnd));
        last.unwrap().1
    }

    /// A slow program gets to a move: the window lands there and says so.
    fn lands(wm: &mut WindowManager, platform: &FakePlatform, hwnd: isize, at: Rect) {
        alters(platform, hwnd, |w| {
            w.rect = at;
            w.frame = at;
        });
        sends(wm, WindowEventKind::LocationChange, hwnd);
    }

    fn small_screen() -> MonitorInfo {
        MonitorInfo {
            id: MonitorId(7),
            size: Rect::new(0, 0, 1080, 1920),
            work_area: Rect::new(0, 0, 1080, 1920),
            ..portrait_screen()
        }
    }

    #[test]
    fn a_game_that_carries_out_a_move_after_its_screen_went_is_brought_back() {
        let (mut wm, platform) = manager_focused_on(vec![window(1, "Editor")], Hwnd(1));
        // The game fills a new screen that Mochi has not heard of yet.
        platform.windows.lock().unwrap().push(window(2, "Game"));
        goes_fullscreen(&platform, Hwnd(2), small_screen().size);
        sends(&mut wm, WindowEventKind::Shown, 2);
        let old = sent_to(&platform, 2);
        platform.set_monitors(vec![small_screen()]);
        wm.on_event(Event::Monitors(MonitorEventKind::DisplayChange));
        assert!(!small_screen().size.intersects(&old), "{old:?}");

        lands(&mut wm, &platform, 2, old);

        let now = sent_to(&platform, 2);
        assert!(small_screen().size.contains_rect(&now), "left at {now:?}");
    }

    #[test]
    fn a_floating_window_that_lands_on_no_screen_is_brought_back() {
        for paused in [false, true] {
            let (mut wm, platform) =
                manager_focused_on(vec![window(1, "Editor"), window(2, "Notes")], Hwnd(2));
            let old = sent_to(&platform, 2);
            wm.handle_command(Command::ToggleFloat);
            platform.set_monitors(vec![small_screen()]);
            if paused {
                wm.handle_command(Command::TogglePause);
                wm.on_event(Event::Monitors(MonitorEventKind::DisplayChange));
                lands(&mut wm, &platform, 2, old);
                assert_eq!(sent_to(&platform, 2), old, "moved in a pause");
                wm.handle_command(Command::TogglePause);
            } else {
                // It lands before Mochi hears of the screens.
                lands(&mut wm, &platform, 2, old);
                wm.on_event(Event::Monitors(MonitorEventKind::DisplayChange));
            }
            let now = sent_to(&platform, 2);
            assert!(
                small_screen().size.contains_rect(&now),
                "paused {paused}: left at {now:?}"
            );
        }
    }

    #[test]
    fn a_window_let_go_of_that_lands_on_no_screen_is_brought_back() {
        for late in [false, true] {
            let (mut wm, platform) =
                manager_focused_on(vec![window(1, "Editor"), window(2, "Notes")], Hwnd(2));
            let old = sent_to(&platform, 2);
            wm.handle_command(Command::Unmanage);
            assert!(!wm.core.is_managed(WindowId(2)));
            platform.set_monitors(vec![small_screen()]);
            if late {
                wm.on_event(Event::Monitors(MonitorEventKind::DisplayChange));
                lands(&mut wm, &platform, 2, old);
            } else {
                lands(&mut wm, &platform, 2, old);
                wm.on_event(Event::Monitors(MonitorEventKind::DisplayChange));
            }
            let now = sent_to(&platform, 2);
            assert!(
                small_screen().size.contains_rect(&now),
                "late {late}: left at {now:?}"
            );
        }
    }

    #[test]
    fn a_scratchpad_that_lands_on_no_screen_is_brought_back() {
        let (mut wm, platform) = scratch_manager(vec![
            process_window(1, "Editor", 10),
            process_window(2, "scratch", 20),
        ]);
        toggle(&mut wm);
        let old = sent_to(&platform, 2);
        let screen = MonitorInfo {
            size: Rect::new(0, 0, 640, 480),
            work_area: Rect::new(0, 0, 640, 480),
            ..small_screen()
        };
        assert!(!screen.size.intersects(&old), "{old:?}");
        platform.set_monitors(vec![screen.clone()]);
        wm.on_event(Event::Monitors(MonitorEventKind::DisplayChange));

        lands(&mut wm, &platform, 2, old);

        let now = sent_to(&platform, 2);
        assert!(screen.size.contains_rect(&now), "left at {now:?}");
    }

    #[test]
    fn a_game_that_changed_screens_while_hidden_is_filed_there_once_it_shows() {
        for back in [WindowEventKind::Uncloaked, WindowEventKind::Shown] {
            let (mut wm, platform) = manager_on_focused_on(
                vec![window(1, "Game"), window_on_portrait(2, "Editor")],
                vec![main_screen(), portrait_screen()],
                Hwnd(1),
            );
            goes_fullscreen(&platform, Hwnd(1), main_screen().size);
            sends(&mut wm, WindowEventKind::LocationChange, 1);
            wm.handle_command(Command::FocusWorkspace { index: 1 });
            assert!(wm.we_hid(Hwnd(1)));
            goes_fullscreen(&platform, Hwnd(1), portrait_screen().size);
            wm.on_event(Event::Monitors(MonitorEventKind::DisplayChange));
            wm.handle_command(Command::FocusWorkspace { index: 0 });

            sends(&mut wm, back, 1);

            let at = wm.core.locate_window(WindowId(1)).unwrap().0;
            assert_eq!(at, 1, "{back:?}: a switch on the other screen hides it");
            assert!(!wm.is_put_away(Hwnd(1)));
        }
    }

    #[test]
    fn a_tile_behind_a_game_that_lands_on_no_screen_is_brought_back() {
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Game"), window(2, "Notes")], Hwnd(1));
        let old = sent_to(&platform, 2);
        goes_fullscreen(&platform, Hwnd(1), small_screen().size);
        platform.set_monitors(vec![small_screen()]);
        wm.on_event(Event::Monitors(MonitorEventKind::DisplayChange));
        platform.history.lock().unwrap().push((Hwnd(2), old));
        wm.placed.borrow_mut().insert(Hwnd(2), old);

        lands(&mut wm, &platform, 2, old);

        let now = sent_to(&platform, 2);
        assert!(small_screen().size.contains_rect(&now), "left at {now:?}");
    }

    #[test]
    fn a_window_its_program_keeps_off_screen_stays_there() {
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Editor"), window(2, "Notes")], Hwnd(2));
        wm.handle_command(Command::ToggleFloat);
        platform.history.lock().unwrap().clear();
        lands(
            &mut wm,
            &platform,
            2,
            Rect::new(-32000, -32000, -31200, -31400),
        );
        wm.on_event(Event::Monitors(MonitorEventKind::DisplayChange));
        let moved = platform.history.lock().unwrap().clone();
        assert!(moved.iter().all(|(h, _)| *h != Hwnd(2)), "{moved:?}");
    }

    #[test]
    fn a_floating_window_hidden_when_its_screen_goes_comes_back_on_one() {
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Editor"), window(2, "Notes")], Hwnd(2));
        wm.core.window_hiding_behaviour = HidingBehaviour::Hide;
        wm.handle_command(Command::ToggleFloat);
        // The user drags it to a part of the desk the next screen will not cover.
        let dragged = Rect::new(2000, 200, 2800, 900);
        lands(&mut wm, &platform, 2, dragged);
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        assert!(wm.we_hid(Hwnd(2)));

        // A hidden window is not moved by Windows when its screen goes.
        platform.set_monitors(vec![small_screen()]);
        wm.on_event(Event::Monitors(MonitorEventKind::DisplayChange));
        wm.handle_command(Command::FocusWorkspace { index: 0 });

        let now = sent_to(&platform, 2);
        assert!(
            small_screen().size.contains_rect(&now),
            "shown again on no screen at all: {now:?}"
        );
    }

    /// A floating window at `at` on a workspace nobody looks at.
    fn hidden_floating(at: Rect) -> (WindowManager, Arc<FakePlatform>) {
        let (mut wm, platform) =
            manager_focused_on(vec![window(1, "Editor"), window(2, "Notes")], Hwnd(2));
        wm.core.window_hiding_behaviour = HidingBehaviour::Hide;
        wm.handle_command(Command::ToggleFloat);
        lands(&mut wm, &platform, 2, at);
        wm.handle_command(Command::FocusWorkspace { index: 1 });
        assert!(wm.we_hid(Hwnd(2)));
        (wm, platform)
    }

    fn screens_are(wm: &mut WindowManager, platform: &FakePlatform, screens: Vec<MonitorInfo>) {
        platform.set_monitors(screens);
        wm.on_event(Event::Monitors(MonitorEventKind::DisplayChange));
    }

    #[test]
    fn a_hidden_floating_window_goes_home_after_sleep_and_after_a_game() {
        let dragged = Rect::new(1500, 900, 2900, 1700);
        let (mut wm, platform) = hidden_floating(dragged);
        let desk = platform.monitors().unwrap();
        // One stand-in after the other, both too small for the window.
        for (width, height) in [(1024, 768), (1280, 720)] {
            screens_are(
                &mut wm,
                &platform,
                vec![MonitorInfo {
                    size: Rect::new(0, 0, width, height),
                    work_area: Rect::new(0, 0, width, height),
                    ..small_screen()
                }],
            );
            let fetched_to = sent_to(&platform, 2);
            assert!(fetched_to.right <= 1280, "left on no screen");
            lands(&mut wm, &platform, 2, fetched_to);
        }
        screens_are(&mut wm, &platform, desk);
        assert_eq!(sent_to(&platform, 2), dragged);
    }

    #[test]
    fn a_fetched_window_goes_home_after_a_pause_in_which_its_screen_came_back() {
        let dragged = Rect::new(1500, 900, 2900, 1700);
        let (mut wm, platform) = hidden_floating(dragged);
        let desk = platform.monitors().unwrap();
        screens_are(&mut wm, &platform, vec![small_screen()]);
        let fetched_to = sent_to(&platform, 2);
        lands(&mut wm, &platform, 2, fetched_to);

        wm.handle_command(Command::TogglePause);
        screens_are(&mut wm, &platform, desk);
        assert_eq!(sent_to(&platform, 2), fetched_to, "moved in a pause");
        wm.handle_command(Command::TogglePause);
        assert_eq!(sent_to(&platform, 2), dragged);
    }

    #[test]
    fn a_fetched_window_goes_home_after_a_pause_with_a_smaller_screen_in_between() {
        let dragged = Rect::new(1900, 1300, 2500, 1700);
        let (mut wm, platform) = hidden_floating(dragged);
        let desk = platform.monitors().unwrap();
        let screen = |width, height| {
            vec![MonitorInfo {
                size: Rect::new(0, 0, width, height),
                work_area: Rect::new(0, 0, width, height),
                ..small_screen()
            }]
        };
        screens_are(&mut wm, &platform, screen(1800, 1200));
        let fetched_to = sent_to(&platform, 2);
        assert_ne!(fetched_to, dragged, "never fetched");
        lands(&mut wm, &platform, 2, fetched_to);

        wm.handle_command(Command::TogglePause);
        // The place it was fetched to is on no screen now.
        screens_are(&mut wm, &platform, screen(600, 400));
        screens_are(&mut wm, &platform, desk);
        assert_eq!(sent_to(&platform, 2), fetched_to, "moved in a pause");
        wm.handle_command(Command::TogglePause);
        assert_eq!(sent_to(&platform, 2), dragged);
    }

    #[test]
    fn a_fetched_window_the_user_moved_stays_when_the_screen_is_back() {
        let (mut wm, platform) = hidden_floating(Rect::new(1500, 900, 2900, 1700));
        let desk = platform.monitors().unwrap();
        screens_are(&mut wm, &platform, vec![small_screen()]);
        let fetched_to = sent_to(&platform, 2);
        lands(&mut wm, &platform, 2, fetched_to);
        // The user takes it somewhere else.
        let chosen = Rect::new(40, 60, 840, 660);
        wm.handle_command(Command::FocusWorkspace { index: 0 });
        lands(&mut wm, &platform, 2, chosen);
        screens_are(&mut wm, &platform, desk);
        assert_eq!(
            platform.window_info(Hwnd(2)).unwrap().visible_frame(),
            chosen
        );
    }
}
