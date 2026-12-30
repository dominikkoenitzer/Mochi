//! Mochi's own hotkey daemon: a low-level keyboard hook on its own thread.
//!
//! `WH_KEYBOARD_LL` is the only mechanism that can bind a key Windows or another
//! application has already taken, and the only one that can hand a game every
//! key on demand. It comes with two duties, and this module exists to keep both.
//!
//! **Be fast.** The callback runs inside the raw input path for every key press
//! on the desktop. Windows silently removes a hook whose callback overruns
//! `LowLevelHooksTimeout` (300 ms by default), so this one does a hash lookup
//! and a non-blocking channel send and nothing else. No locks: the bindings and
//! the active `mode` live in thread-local storage on the hook thread and a
//! reload is *posted* to that thread as a message rather than shared with it,
//! and the one thing that is shared, which of them are live, is a single atomic.
//!
//! **Notice when the hook is gone.** Fast is not always fast enough: a callback
//! that overruns once, because the machine was paging or a game had every
//! core, gets the hook removed without a word to the process, and every
//! binding goes quiet until Mochi restarts. So the hook thread also reads the
//! keyboard's raw input, which reaches it whether the hook is installed or
//! not, and installs the hook again when keys arrive that the hook never saw.
//! `HookWatch` decides when.
//!
//! **Swallow nothing that was not asked for.** A key press is only ever
//! withheld from the desktop when it matches a binding exactly. Every other key,
//! including every key that merely starts with the right modifiers, is passed
//! straight on. If Mochi dies the hook dies with the process and the keyboard is
//! the system's again, which is why there is no state to repair after a crash.
//!
//! **Leave no menu open.** Swallowing the key but not the modifier leaves the
//! application in front with Alt going down and coming back up and nothing in
//! between, which `DefWindowProc` reads as "activate the menu bar". Measured on
//! a real window with a real menu bar, by
//! `an_alt_binding_does_not_leave_the_application_in_menu_mode` in
//! `crates/mochi/tests/e2e_testbed.rs`: every `alt + key` binding used to leave
//! the window sitting in its File menu. A swallowed press under Alt or Win now
//! injects one masking keystroke, so the modifier is no longer a bare press.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::thread::JoinHandle;

use anyhow::{Context, Result, anyhow};
use mochi_hotkey::{Action, Bindings, Key, ModeState, Modifiers, Shell, Trigger};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LWIN, VK_MENU,
    VK_RCONTROL, VK_RMENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::Input::{
    RAWINPUTDEVICE, RIDEV_INPUTSINK, RIDEV_REMOVE, RegisterRawInputDevices,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    HHOOK, HWND_MESSAGE, KBDLLHOOKSTRUCT, MSG, PostThreadMessageW, RegisterClassW,
    SPI_GETKEYBOARDDELAY, SPI_GETKEYBOARDSPEED, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    SetWindowsHookExW, SystemParametersInfoW, TranslateMessage, UnhookWindowsHookEx,
    WH_KEYBOARD_LL, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_INPUT, WM_KEYDOWN, WM_KEYUP, WM_QUIT,
    WM_SYSKEYDOWN, WM_SYSKEYUP, WNDCLASSW,
};
use windows::core::w;

use super::{Event, EventSender, raw};

/// `HC_ACTION`: the hook has a real key event to look at.
const HC_ACTION: i32 = 0;

/// Hand the hook thread a new set of bindings. `wparam` is a leaked `Box`.
const MSG_REPLACE: u32 = WM_APP + 1;

/// Which bindings are live, as a [`Gate`] discriminant.
///
/// The one piece of hotkey state that is shared rather than posted. A gate
/// change has to be in force the moment the command that asked for it answers:
/// `mochic set-hotkeys disable` that returns while the next key press still
/// fires is wrong, and a message the hook thread has not read yet would do
/// exactly that. One integer is cheap to share and the hook reads it on every
/// press anyway.
static GATE: AtomicUsize = AtomicUsize::new(0);

/// How many times the gate has been set, so the hook can tell that it was even
/// when it is back where it started.
///
/// Game mode and `set-hotkeys disable` both end any `mode`, and turning them
/// off again before a single key was pressed must not bring the mode back.
static GATE_CHANGES: AtomicUsize = AtomicUsize::new(0);

/// Which bindings the hook lets through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Gate {
    /// Every binding fires. The normal state.
    #[default]
    All,
    /// Only the binding that leaves game mode fires, so the game in front gets
    /// every other key on the keyboard.
    GameMode,
    /// Nothing fires. The hook stays installed and swallows nothing at all;
    /// `mochic set-hotkeys enable` from a terminal brings it back.
    Off,
}

impl Gate {
    /// A short name for logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::GameMode => "game-mode",
            Self::Off => "off",
        }
    }

    const fn from_usize(value: usize) -> Self {
        match value {
            1 => Self::GameMode,
            2 => Self::Off,
            _ => Self::All,
        }
    }

    const fn as_usize(self) -> usize {
        match self {
            Self::All => 0,
            Self::GameMode => 1,
            Self::Off => 2,
        }
    }

    /// Whether an action survives this gate.
    fn admits(self, action: &Action) -> bool {
        match self {
            Self::All => true,
            Self::GameMode => matches!(
                action,
                Action::Command(mochi_client::Command::ToggleGameMode)
            ),
            Self::Off => false,
        }
    }
}

thread_local! {
    /// The bindings the hook matches against. Only the hook thread touches this.
    static BINDINGS: RefCell<Bindings> = RefCell::new(Bindings::default());
    /// Which of the file's modes the next press is matched in.
    ///
    /// Lives here and nowhere else: the press that switches it is read on this
    /// thread, and so is the next one, which has to see the switch already.
    /// Nothing else asks, so nothing has to be shared.
    static MODE: Cell<ModeState> = const { Cell::new(ModeState::new()) };
    /// The [`GATE_CHANGES`] the active mode was entered under.
    static MODE_GATE: Cell<usize> = const { Cell::new(0) };
    /// The key whose press last switched the mode: see [`decide`].
    static SWITCH_KEY: Cell<Option<Key>> = const { Cell::new(None) };
    /// Where a match is reported.
    static SENDER: RefCell<Option<EventSender>> = const { RefCell::new(None) };
    /// Whether the hook has swallowed every press of each key that is down.
    ///
    /// A release has to go the same way its press went, and *both* directions
    /// have to be recorded to know which way that was.
    ///
    /// Recording only the swallowed ones is not enough, because a key can stop
    /// being a hotkey while it is still held. Hold `alt + p` past the repeat
    /// delay and then let go of Alt: the repeats stop matching and reach the
    /// application, and a release that is swallowed on the strength of the
    /// first press leaves that key **latched down** in it. The application goes
    /// on repeating a character until the key is pressed again. The mirror case
    /// is a plain key held while Alt is pressed, which starts matching
    /// half way through. Its release is owed to the application all the same.
    ///
    /// Sixteen slots is more than a keyboard can report at once. A press that
    /// does not fit is never swallowed: see [`record_press`].
    ///
    /// Each slot also keeps the time of its key's last down, which tells a
    /// repeat from a fresh press: see [`is_repeat`].
    static PRESSES: RefCell<[(u16, bool, u32); 16]> = const { RefCell::new([(0, false, 0); 16]) };
    /// Whether the hook is still being called: see [`HookWatch`].
    static WATCH: Cell<HookWatch> = const { Cell::new(HookWatch::new()) };
    /// Whether raw input has arrived yet, so the log can say it does once.
    static RAW_SEEN: Cell<bool> = const { Cell::new(false) };
}

/// The longest a hook call and the raw input of the same key can sit apart, in
/// milliseconds: the highest `LowLevelHooksTimeout` Windows honours. Windows
/// waits at most that long for the callback before it hands the key on, so a
/// live hook is always called within this much of the key's raw input.
const HOOK_TIMEOUT_MS: u32 = 1000;

/// Tells from the keyboard's raw input whether Windows still calls the hook.
///
/// Raw input and the hook both see every key, and nothing the process can do
/// stops raw input from arriving. A raw key with no hook call within
/// [`HOOK_TIMEOUT_MS`] on either side of it therefore means the hook is gone.
/// Which of the two arrives first is not fixed, so a raw key the hook has not
/// answered yet is only remembered, and judged by the next raw key that comes
/// after the window has passed.
///
/// One reinstall is allowed per stretch without a hook call. Windows withholds
/// keys from the hook on purpose when the window in front runs as
/// administrator, and reinstalling on every key there would change nothing. A
/// new window in front allows one more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HookWatch {
    /// The time of the last key the hook was called for.
    called: Option<u32>,
    /// The first raw key since then that the hook has not answered.
    unanswered: Option<u32>,
    /// A reinstall was asked for and the hook has not been called since.
    asked: bool,
}

impl HookWatch {
    const fn new() -> Self {
        Self {
            called: None,
            unanswered: None,
            asked: false,
        }
    }

    /// The hook was called for a key that happened at `time`.
    const fn hook_called(&mut self, time: u32) {
        self.called = Some(time);
        self.unanswered = None;
        self.asked = false;
    }

    /// Raw input for a key arrived at `time`. True when the hook is gone and
    /// has to be installed again.
    fn raw_key(&mut self, time: u32) -> bool {
        // Signed, so a hook call stamped a moment after the raw message still
        // counts as near it.
        let near = |at: u32| time.wrapping_sub(at).cast_signed() <= HOOK_TIMEOUT_MS.cast_signed();
        if self.called.is_some_and(near) {
            self.unanswered = None;
            return false;
        }
        let Some(first) = self.unanswered else {
            self.unanswered = Some(time);
            return false;
        };
        if near(first) || self.asked {
            return false;
        }
        self.unanswered = None;
        self.asked = true;
        true
    }

    /// Another window came to the front.
    const fn foreground_changed(&mut self) {
        self.asked = false;
    }
}

/// True while the key is physically down, according to the async key state.
fn down(key: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY) -> bool {
    // The high bit is the physical state; the low bit is the toggle state and
    // would make CapsLock look like a permanently held modifier.
    (unsafe { GetAsyncKeyState(i32::from(key.0)) } as u16 & 0x8000) != 0
}

/// The modifiers held right now.
///
/// AltGr is the reason this is not four `GetAsyncKeyState` calls. On a Swiss
/// German layout, and every other layout with an AltGr, the key reports itself
/// as right Alt *and* left Ctrl, so `@`, `[`, `]`, `{`, `}` and `|` would all
/// look like Ctrl+Alt combinations and a Ctrl+Alt binding would eat them. When
/// the pair is seen together, neither half counts: left Ctrl is discarded and
/// right Alt with it, leaving the other three real modifier keys to speak for
/// themselves.
fn current_modifiers() -> Modifiers {
    let altgr = down(VK_RMENU) && down(VK_LCONTROL);
    let alt = if altgr { down(VK_LMENU) } else { down(VK_MENU) };
    let ctrl = if altgr {
        down(VK_RCONTROL)
    } else {
        down(VK_CONTROL)
    };
    Modifiers {
        alt,
        ctrl,
        shift: down(VK_SHIFT),
        win: down(VK_LWIN) || down(VK_RWIN),
    }
}

/// True for the keys that only ever qualify another key.
///
/// A modifier on its own is never a trigger, so the hook can stop early and
/// never has to consider swallowing one. Anything that swallowed a modifier
/// would strand every application that is watching for it to come back up.
const fn is_modifier(vk: u16) -> bool {
    matches!(
        vk,
        0x10 | 0x11 | 0x12 | 0xA0..=0xA5 | 0x5B | 0x5C // shift, ctrl, alt, their sides, both Win keys
    )
}

/// Records which way a press went, so its release can follow.
///
/// `Some(true)` when this is a fresh press, `Some(false)` when it is
/// auto-repeat by [`is_repeat`], and `None` when there was no room to record
/// it at all. A press that cannot be recorded must not be swallowed: its
/// release would have nothing to follow and would reach the application on
/// its own, which is the latched key this table exists to prevent.
///
/// `time` is the key event's time stamp and `window` the [`repeat_window`].
fn record_press(vk: u16, swallowed: bool, time: u32, window: u32) -> Option<bool> {
    PRESSES.with(|cell| {
        let mut keys = cell.borrow_mut();
        if let Some(slot) = keys.iter_mut().find(|slot| slot.0 == vk) {
            let repeat = time.wrapping_sub(slot.2) <= window;
            *slot = (vk, still_swallowed(slot.1, swallowed, repeat), time);
            return Some(!repeat);
        }
        if !keys.iter().any(|slot| slot.0 == 0) {
            // (see `reclaim`)
            // Full. Not because sixteen keys are really held, but because a
            // key-up is not always delivered: Ctrl-Alt-Del, Win-L and a UAC
            // prompt all switch to the secure desktop, where the release goes
            // to hooks on *that* desktop and never reaches this one. The slot
            // then stays taken for the life of the process. Sixteen of those
            // and every binding starts behaving as if it were auto-repeat,
            // with no way back short of restarting Mochi.
            reclaim(&mut keys, time, window);
        }
        let slot = keys.iter_mut().find(|slot| slot.0 == 0)?;
        *slot = (vk, swallowed, time);
        Some(true)
    })
}

/// Whether a held key's release stays swallowed: only while none of its presses was passed on.
const fn still_swallowed(before: bool, swallowed: bool, repeat: bool) -> bool {
    // A fresh press starts over: the slot may be left from a lost release.
    if repeat {
        before && swallowed
    } else {
        swallowed
    }
}

/// Frees the slots of keys that have not gone down within `window` of `now`.
///
/// Not the async key state: Windows never marks a swallowed key down, so a
/// held bound key would lose its slot and its next repeat would run again. A
/// held key that still repeats goes down again within the window.
fn reclaim(keys: &mut [(u16, bool, u32); 16], now: u32, window: u32) {
    for slot in keys.iter_mut() {
        if slot.0 != 0 && now.wrapping_sub(slot.2) > window {
            *slot = (0, false, 0);
        }
    }
}

/// Whether this release belongs to a press that was swallowed, clearing it.
///
/// A release with no recorded press is passed on. The key was held before the
/// hook was installed, or its press went to another hook first; either way the
/// application may be holding it and is owed the release.
fn take_press(vk: u16) -> bool {
    PRESSES.with(|cell| {
        let mut keys = cell.borrow_mut();
        match keys.iter_mut().find(|slot| slot.0 == vk) {
            Some(slot) => {
                let swallowed = slot.1;
                *slot = (0, false, 0);
                swallowed
            }
            None => false,
        }
    })
}

/// The mark on every key event Mochi injects itself, read back out of
/// `KBDLLHOOKSTRUCT::dwExtraInfo`. "MOCH" as four bytes.
///
/// This is what stops the mask below from feeding itself back: the hook hands
/// a marked event straight to the next hook without looking at it, so it can
/// never match a binding, never be swallowed, and never produce a mask of its
/// own. One integer compare, at the top of the callback.
const MASK_TAG: usize = 0x4D4F_4348;

/// The key the mask presses: plain Ctrl.
///
/// It has to be a key that does nothing on its own in any application, and
/// Ctrl is the one key that is *defined* to do nothing on its own: it only ever
/// qualifies something else. It is also a modifier, and a modifier is never a
/// trigger here, so even without the tag above it could not match a binding or
/// be swallowed. Everything else considered was worse: a function key can be
/// bound by the application in front, `VK_NONCONVERT` does something real under
/// a Japanese IME, and a character key would type.
const MASK_KEY: u16 = 0x11;

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION {
        let event = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let mut watch = WATCH.get();
        watch.hook_called(event.time);
        WATCH.set(watch);
        // Mochi's own mask, on its way out. Never looked at twice.
        if event.dwExtraInfo == MASK_TAG {
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }

        let vk = event.vkCode as u16;
        let message = wparam.0 as u32;

        if matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN) {
            if !is_modifier(vk) {
                let window = repeat_window();
                let matched = press(vk, event.time, window);
                // Every press is recorded, matched or not, so that the release
                // follows the press the application actually saw.
                if let Some(first) = record_press(vk, matched.is_some(), event.time, window)
                    && let Some(modifiers) = matched
                {
                    // Only the first press of a held key masks: auto-repeat is
                    // still inside the same Alt, which is already masked.
                    if first && opens_a_menu(modifiers) {
                        mask_the_modifier();
                    }
                    return LRESULT(1);
                }
            }
        } else if matches!(message, WM_KEYUP | WM_SYSKEYUP) && take_press(vk) {
            return LRESULT(1);
        }
    }

    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Whether these modifiers open a menu when they go down and come up again
/// with nothing in between.
///
/// Alt is the measured one: on a window with a menu bar, `DefWindowProc` reads
/// that sequence as "activate the menu bar", and since the key in the middle
/// was swallowed the application never saw anything in between. The Win key is
/// the same sequence with the Start menu. Ctrl and Shift open nothing.
const fn opens_a_menu(modifiers: Modifiers) -> bool {
    // Not when the chord already carries Ctrl. The mask exists to put
    // SOMETHING between the modifier going down and coming up, and a Ctrl the
    // user is physically holding already is that something. Sending the mask
    // anyway means injecting a Ctrl RELEASE while their finger is still on the
    // key, which tells the application the modifier is up when it is not: the
    // mirror image of the latched-key bug the press table exists to prevent.
    // It also stops Mochi manufacturing the Ctrl+Shift chord Windows reads as
    // "switch keyboard layout", which every `alt + shift + ...` binding was
    // producing on a machine with two input methods installed.
    (modifiers.alt || modifiers.win) && !modifiers.ctrl
}

/// Gives the application in front one keystroke to see between the modifier
/// going down and coming up, so that the modifier no longer reads as a bare
/// press.
///
/// Costs one `SendInput` of two events inside the hook callback, which is a few
/// microseconds and only on a press that was Mochi's anyway. The events are
/// tagged, so when they come back through this hook they are passed on at the
/// first line; nothing can loop here.
fn mask_the_modifier() {
    let event = |up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(MASK_KEY),
                wScan: 0,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                time: 0,
                dwExtraInfo: MASK_TAG,
            },
        },
    };

    let inputs = [event(false), event(true)];
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        // Nothing to repair: the worst case is the menu bar the mask was
        // meant to prevent, which is what the desktop did before it existed.
        tracing::debug!("the desktop refused the masking keystroke");
    }
}

/// Whether this press is auto-repeat: the key's last press is recorded, its
/// release has not come yet, and it went down no longer than `window` ago.
///
/// Not the async key state: Windows never marks a swallowed key down, so every
/// repeat of a bound key would read as a fresh press. The time matters because
/// a release can be lost, and without it the next real press of that key would
/// read as a repeat and be held.
fn is_repeat(vk: u16, time: u32, window: u32) -> bool {
    PRESSES.with(|cell| {
        cell.borrow()
            .iter()
            .any(|slot| slot.0 == vk && time.wrapping_sub(slot.2) <= window)
    })
}

/// The longest gap, in milliseconds, between two downs of a held key: the
/// keyboard repeat delay or the repeat period, whichever is longer, with half
/// again on top for a busy machine.
fn repeat_window() -> u32 {
    let read = |action, fallback| {
        let mut value = 0u32;
        let read = unsafe {
            SystemParametersInfoW(
                action,
                0,
                Some((&raw mut value).cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
        };
        if read.is_ok() { value } else { fallback }
    };
    repeat_window_for(read(SPI_GETKEYBOARDDELAY, 3), read(SPI_GETKEYBOARDSPEED, 0))
}

/// [`repeat_window`] for a delay setting of 0 to 3 (250 to 1000 ms) and a speed
/// setting of 0 to 31 (about 2.5 to 30 repeats a second).
fn repeat_window_for(delay: u32, speed: u32) -> u32 {
    let delay = (delay.min(3) + 1) * 250;
    let period = 62_000 / (155 + 55 * speed.min(31));
    delay.max(period) * 3 / 2
}

/// Forgets every recorded press, for a switch of the input desktop.
///
/// Ctrl-Alt-Del, Win-L and a UAC prompt move the keyboard to the secure
/// desktop, and a key released there never sends its release to this hook.
fn forget_presses() {
    PRESSES.with(|cell| *cell.borrow_mut() = [(0, false, 0); 16]);
}

unsafe extern "system" fn desktop_switched(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _window: windows::Win32::Foundation::HWND,
    _id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    forget_presses();
}

unsafe extern "system" fn foreground_changed(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _window: windows::Win32::Foundation::HWND,
    _id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    let mut watch = WATCH.get();
    watch.foreground_changed();
    WATCH.set(watch);
}

/// A watch for one system event, removed again when dropped.
struct EventWatch(HWINEVENTHOOK);

/// The signature `SetWinEventHook` calls back with.
type WinEventProc = unsafe extern "system" fn(HWINEVENTHOOK, u32, HWND, i32, i32, u32, u32);

impl EventWatch {
    /// Starts it on the hook thread, which gets the callback and owns the
    /// state it changes. `lost` says what goes missing when it cannot start.
    fn start(event: u32, callback: WinEventProc, lost: &str) -> Self {
        let hook = unsafe {
            SetWinEventHook(
                event,
                event,
                None,
                Some(callback),
                0,
                0,
                windows::Win32::UI::WindowsAndMessaging::WINEVENT_OUTOFCONTEXT,
            )
        };
        if hook.is_invalid() {
            tracing::warn!("{lost}");
        }
        Self(hook)
    }
}

impl Drop for EventWatch {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { UnhookWinEvent(self.0) };
        }
    }
}

/// The window the keyboard's raw input is delivered to, on the hook thread.
///
/// Message only: it has no pixels, no taskbar button and takes no broadcasts.
/// Raw input needs a window to land in, and nothing else here does.
struct RawWatch(HWND);

/// The HID usage page and usage of a keyboard.
const KEYBOARD_USAGE: (u16, u16) = (0x01, 0x06);

unsafe extern "system" fn raw_window(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // Windows frees the raw input buffer here, so every WM_INPUT has to pass.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

impl RawWatch {
    /// Starts it, or says why not. Without it a lost hook is found only by a
    /// reload, which is how it was before.
    fn start(instance: HINSTANCE) -> Option<Self> {
        let class = WNDCLASSW {
            lpfnWndProc: Some(raw_window),
            hInstance: instance,
            lpszClassName: w!("MochiKeyWatch"),
            ..Default::default()
        };
        // A zero atom usually means the class is already registered, which is fine.
        let _ = unsafe { RegisterClassW(&raw const class) };
        let window = match unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("MochiKeyWatch"),
                w!("Mochi"),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(instance),
                None,
            )
        } {
            Ok(window) => window,
            Err(e) => {
                tracing::warn!(error = %e, "could not watch the keyboard, so a lost hook stays lost until a reload");
                return None;
            }
        };
        let device = RAWINPUTDEVICE {
            usUsagePage: KEYBOARD_USAGE.0,
            usUsage: KEYBOARD_USAGE.1,
            // Every key, not only the ones typed into this window.
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: window,
        };
        if let Err(e) =
            unsafe { RegisterRawInputDevices(&[device], size_of::<RAWINPUTDEVICE>() as u32) }
        {
            tracing::warn!(error = %e, "could not watch the keyboard, so a lost hook stays lost until a reload");
            let _ = unsafe { DestroyWindow(window) };
            return None;
        }
        Some(Self(window))
    }
}

impl Drop for RawWatch {
    fn drop(&mut self) {
        let device = RAWINPUTDEVICE {
            usUsagePage: KEYBOARD_USAGE.0,
            usUsage: KEYBOARD_USAGE.1,
            dwFlags: RIDEV_REMOVE,
            hwndTarget: HWND::default(),
        };
        let _ = unsafe { RegisterRawInputDevices(&[device], size_of::<RAWINPUTDEVICE>() as u32) };
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

/// What the hook does with one press.
#[derive(Debug, Clone, PartialEq)]
enum Press {
    /// Not a binding of the active mode: the application gets it.
    Theirs,
    /// A binding's: swallowed, and its action runs.
    Run(Action),
    /// A held key repeating a binding that runs once per press: swallowed,
    /// and nothing runs.
    Held,
}

/// Matches one press in the active mode, through the gate. A repeat runs only
/// an action that [`Action::repeats`]; any other is swallowed and switches no
/// mode.
///
/// `switch_key` is the key whose fresh press last switched the mode. Its
/// repeats are swallowed too, since the new mode may not bind that key and
/// they would reach the application as typed keys.
fn decide(
    bindings: &Bindings,
    mode: &mut ModeState,
    gate: Gate,
    trigger: Trigger,
    repeat: bool,
    switch_key: &mut Option<Key>,
) -> Press {
    if repeat && *switch_key == Some(trigger.key) {
        return Press::Held;
    }
    if !repeat {
        *switch_key = None;
    }
    let mut next = *mode;
    let Some(binding) = next.press(bindings, trigger, |action| gate.admits(action)) else {
        return Press::Theirs;
    };
    if repeat && !binding.action.repeats() {
        return Press::Held;
    }
    if !repeat && next.active() != mode.active() {
        *switch_key = Some(trigger.key);
    }
    *mode = next;
    Press::Run(binding.action.clone())
}

/// Matches one key press and reports it. The modifiers that were held when it
/// matched, or `None` when the press was not ours.
fn press(vk: u16, time: u32, window: u32) -> Option<Modifiers> {
    let trigger = Trigger {
        modifiers: current_modifiers(),
        key: Key::new(vk),
    };
    let repeat = is_repeat(vk, time, window);

    let gate = Gate::from_usize(GATE.load(Ordering::Relaxed));
    let decided = BINDINGS.with(|cell| {
        let bindings = cell.borrow();
        let mut mode = MODE.get();
        // Game mode and hotkeys off belong to the top level. Whatever mode
        // was active when either started is over: the one key game mode keeps
        // lives at the top level, and coming back from either should not
        // land the user in a mode they entered before it.
        let changes = GATE_CHANGES.load(Ordering::Relaxed);
        if gate != Gate::All || changes != MODE_GATE.get() {
            mode.reset();
            MODE_GATE.set(changes);
        }
        let mut switch_key = SWITCH_KEY.get();
        let decided = decide(&bindings, &mut mode, gate, trigger, repeat, &mut switch_key);
        MODE.set(mode);
        SWITCH_KEY.set(switch_key);
        decided
    });

    let action = match decided {
        Press::Theirs => return None,
        Press::Held => return Some(trigger.modifiers),
        Press::Run(action) => action,
    };

    SENDER.with(|cell| {
        if let Some(tx) = cell.borrow().as_ref() {
            // A full or closed channel means the loop is gone or hopelessly
            // behind. Dropping the key press is the right answer either way:
            // the hook must not block the desktop's input.
            let _ = tx.send(Event::Hotkey {
                trigger,
                action: Box::new(action),
            });
        }
    });
    Some(trigger.modifiers)
}

/// The keyboard hook and the thread that pumps it.
pub struct HotkeyDaemon {
    thread_id: u32,
    handle: Option<JoinHandle<()>>,
    count: usize,
}

impl HotkeyDaemon {
    /// Installs the hook on a fresh thread and starts matching.
    pub fn start(tx: EventSender, bindings: Bindings) -> Result<Self> {
        let (ready_tx, ready_rx) = channel::<Result<u32, String>>();
        let count = bindings.len();
        GATE.store(Gate::All.as_usize(), Ordering::Relaxed);

        let handle = std::thread::Builder::new()
            .name("mochi-hotkeys".into())
            .spawn(move || hotkey_thread(tx, bindings, ready_tx))
            .context("could not spawn the hotkey thread")?;

        let thread_id = ready_rx
            .recv()
            .context("the hotkey thread died during startup")?
            .map_err(|e| anyhow!("{e}"))?;

        tracing::info!(thread_id, bindings = count, "hotkeys ready");
        Ok(Self {
            thread_id,
            handle: Some(handle),
            count,
        })
    }

    /// How many bindings are loaded.
    pub const fn bindings(&self) -> usize {
        self.count
    }

    /// Which bindings are live.
    pub fn gate(&self) -> Gate {
        Gate::from_usize(GATE.load(Ordering::Relaxed))
    }

    /// Hands the hook thread a new set of bindings, for a reload.
    ///
    /// The box is leaked into the message and claimed again on the other side.
    /// If the post fails the thread is already gone, so it is reclaimed here
    /// instead.
    pub fn replace(&mut self, bindings: Bindings) {
        self.count = bindings.len();
        let raw = Box::into_raw(Box::new(bindings));
        if let Err(e) = unsafe {
            PostThreadMessageW(self.thread_id, MSG_REPLACE, WPARAM(raw as usize), LPARAM(0))
        } {
            tracing::warn!(error = %e, "could not hand the new bindings to the hotkey thread");
            drop(unsafe { Box::from_raw(raw) });
        }
    }

    /// Changes which bindings fire.
    ///
    /// In force by the time this returns: the hook reads the gate on every key
    /// press, so there is no window in which a key the user just turned off
    /// still acts.
    pub fn set_gate(&mut self, gate: Gate) {
        GATE.store(gate.as_usize(), Ordering::Relaxed);
        GATE_CHANGES.fetch_add(1, Ordering::Relaxed);
        tracing::info!(gate = gate.as_str(), "hotkey gate");
    }

    /// Removes the hook and joins the thread.
    pub fn stop(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        if let Err(e) = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) }
        {
            tracing::warn!(error = %e, "could not post WM_QUIT to the hotkey thread");
        }
        if handle.join().is_err() {
            tracing::error!("the hotkey thread panicked");
        } else {
            tracing::debug!("hotkeys stopped");
        }
    }
}

impl Drop for HotkeyDaemon {
    fn drop(&mut self) {
        self.stop();
    }
}

fn hotkey_thread(tx: EventSender, bindings: Bindings, ready: Sender<Result<u32, String>>) {
    BINDINGS.with(|cell| *cell.borrow_mut() = bindings);
    SENDER.with(|cell| *cell.borrow_mut() = Some(tx));
    WATCH.set(HookWatch::new());
    let _switch = EventWatch::start(
        raw::EVENT_SYSTEM_DESKTOPSWITCH,
        desktop_switched,
        "could not watch for desktop switches, so a lost key release can eat one press",
    );
    let _front = EventWatch::start(
        raw::EVENT_SYSTEM_FOREGROUND,
        foreground_changed,
        "could not watch the foreground, so a lost hook is reinstalled only once",
    );

    let instance = match unsafe { GetModuleHandleW(None) } {
        Ok(h) => h,
        Err(e) => {
            let _ = ready.send(Err(format!("GetModuleHandleW failed: {e}")));
            return;
        }
    };
    let _keys = RawWatch::start(instance.into());

    // The hook has to be installed from the thread that pumps it: the callback
    // is delivered to this thread's message queue.
    let hook = match install(instance.into()) {
        Ok(h) => h,
        Err(e) => {
            let _ = ready.send(Err(format!("SetWindowsHookExW failed: {e}")));
            return;
        }
    };

    let thread_id = unsafe { GetCurrentThreadId() };
    if ready.send(Ok(thread_id)).is_err() {
        let _ = unsafe { UnhookWindowsHookEx(hook) };
        return;
    }

    let hook = pump(hook, instance.into());

    let _ = unsafe { UnhookWindowsHookEx(hook) };
    SENDER.with(|cell| *cell.borrow_mut() = None);
    BINDINGS.with(|cell| *cell.borrow_mut() = Bindings::default());
    MODE.set(ModeState::new());
}

/// Installs the keyboard hook. Must be called on the thread that pumps it.
fn install(instance: HINSTANCE) -> windows::core::Result<HHOOK> {
    // Thread id 0 makes this a global hook.
    unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), Some(instance), 0) }
}

/// The message loop. Returns the live hook when `WM_QUIT` arrives.
fn pump(mut hook: HHOOK, instance: HINSTANCE) -> HHOOK {
    let mut message = MSG::default();
    loop {
        let result = unsafe { GetMessageW(&raw mut message, None, 0, 0) };
        if result.0 <= 0 {
            if result.0 < 0 {
                tracing::error!("GetMessageW failed on the hotkey thread");
            }
            break;
        }

        match message.message {
            MSG_REPLACE => {
                // The other end leaked exactly one box into this message.
                let bindings = *unsafe { Box::from_raw(message.wParam.0 as *mut Bindings) };
                tracing::info!(bindings = bindings.len(), "hotkeys reloaded");
                BINDINGS.with(|cell| *cell.borrow_mut() = bindings);
                // The mode that was active may not exist in the new file, and
                // the file is saved exactly when someone is changing it.
                MODE.set(ModeState::new());

                // Windows silently removes a low-level hook whose callback
                // once overran its timeout, and nothing tells the process it
                // happened. A reload is the user's way of saying a key stopped
                // working, so it always ends with a hook that is certainly
                // installed, and certainly at the front of the chain.
                reinstall(&mut hook, instance);
            }
            WM_INPUT => {
                if !RAW_SEEN.replace(true) {
                    tracing::debug!("raw keyboard input reaches the hook thread");
                }
                let mut watch = WATCH.get();
                let gone = watch.raw_key(message.time);
                WATCH.set(watch);
                if gone {
                    tracing::warn!(
                        "keys reached the keyboard but not the hook, so the hook is installed again"
                    );
                    reinstall(&mut hook, instance);
                }
                unsafe { DispatchMessageW(&raw const message) };
            }
            _ => unsafe {
                let _ = TranslateMessage(&raw const message);
                DispatchMessageW(&raw const message);
            },
        }
    }
    hook
}

/// Swaps `hook` for a freshly installed one, at the front of the chain.
fn reinstall(hook: &mut HHOOK, instance: HINSTANCE) {
    match install(instance) {
        Ok(fresh) => {
            let _ = unsafe { UnhookWindowsHookEx(*hook) };
            *hook = fresh;
        }
        Err(e) => tracing::error!(error = %e, "could not reinstall the keyboard hook"),
    }
}

/// Starts a shell binding's command line, detached, with no console window,
/// and says whether it was started.
///
/// Nothing is waited for and nothing is read back: a hotkey that starts a
/// program has done its job the moment the program is running. The child is
/// reaped by the system, not by Mochi.
///
/// A Mochi running as administrator starts the command with the desktop
/// shell's rights, not its own: the hotkey file is the user's to change, and
/// a binding must not become a way to run a program elevated. With no shell
/// to take those rights from, it starts nothing.
pub fn run_shell(shell: Shell, line: &str) -> bool {
    use std::os::windows::process::CommandExt;

    use crate::platform::user::{self, Rights};

    /// `CREATE_NO_WINDOW`: no console flashes up for a `cmd` or `pwsh` line.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    match user::launch_rights() {
        Rights::Own => {}
        Rights::Shell(parent) => {
            return match user::spawn_as_shell(parent, &command_line(shell, line)) {
                Ok(pid) => {
                    tracing::info!(
                        pid,
                        shell = %shell,
                        line,
                        "hotkey ran a command with the desktop user's rights"
                    );
                    true
                }
                Err(e) => {
                    tracing::error!(error = %e, shell = %shell, line, "hotkey command did not start");
                    false
                }
            };
        }
        Rights::None => {
            tracing::error!(
                shell = %shell,
                line,
                "hotkey command not started: mochi runs as administrator and there is no desktop shell to start it with the user's own rights"
            );
            return false;
        }
    }

    let mut command = std::process::Command::new(shell.program());
    match shell.raw_tail(line) {
        Some(tail) => command.raw_arg(tail),
        None => command.args(shell.args_for(line)),
    };
    command.creation_flags(CREATE_NO_WINDOW);

    match command.spawn() {
        Ok(child) => {
            tracing::info!(pid = child.id(), shell = %shell, line, "hotkey ran a command");
            true
        }
        Err(e) => {
            tracing::error!(error = %e, shell = %shell, line, "hotkey command did not start");
            false
        }
    }
}

/// The whole command line that makes `shell` run `line`, for a process
/// started without `std::process::Command`.
fn command_line(shell: Shell, line: &str) -> String {
    let tail = shell.raw_tail(line).unwrap_or_else(|| {
        shell
            .args_for(line)
            .iter()
            .map(|argument| crate::platform::user::quote_argument(argument))
            .collect::<Vec<_>>()
            .join(" ")
    });
    format!("{} {tail}", shell.program())
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_command_line_for_the_shell_keeps_the_line_as_typed() {
        let line = r#"echo ran > "C:\a b\c.txt""#;
        assert_eq!(
            super::command_line(super::Shell::Cmd, line),
            format!(r#"cmd.exe /S /C "{line}""#)
        );
        assert_eq!(
            super::command_line(super::Shell::Pwsh, "Get-Date"),
            "pwsh.exe -NoProfile -Command Get-Date"
        );
        assert_eq!(
            super::command_line(super::Shell::Bash, r#"echo "a b""#),
            r#"bash.exe -c "echo \"a b\"""#
        );
    }

    #[test]
    fn a_powershell_line_with_a_quoted_path_reaches_it_as_one_argument() {
        // Both PowerShells split their command line like the C runtime, so bare quotes vanish.
        let line = r#"& "C:\a b\app.exe""#;
        assert_eq!(
            super::command_line(super::Shell::Pwsh, line),
            r#"pwsh.exe -NoProfile -Command "& \"C:\a b\app.exe\"""#
        );
        assert_eq!(
            super::command_line(super::Shell::Powershell, line),
            r#"powershell.exe -NoProfile -Command "& \"C:\a b\app.exe\"""#
        );
    }

    #[test]
    fn a_cmd_line_that_starts_with_a_quote_reaches_cmd_whole() {
        let line = r#""C:\a b\app.exe" --open "C:\c d\e.txt""#;
        assert_eq!(
            super::command_line(super::Shell::Cmd, line),
            format!(r#"cmd.exe /S /C "{line}""#)
        );
    }

    #[test]
    fn a_key_whose_release_never_arrived_does_not_hold_its_slot_for_ever() {
        // Ctrl-Alt-Del, Win-L and a UAC prompt all switch to the secure
        // desktop, so the key-up is delivered to hooks over there and never
        // reaches this one. The slot stayed taken for the life of the process,
        // and sixteen of those left every binding behaving as auto-repeat with
        // no way back short of restarting Mochi.
        let mut keys = [(0u16, false, 0u32); 16];
        for (i, slot) in keys.iter_mut().enumerate() {
            *slot = (u16::try_from(i + 1).unwrap(), true, 1_000);
        }
        // Only key 7 is still held: it went down again a moment ago.
        keys[6].2 = 9_900;
        assert!(
            !keys.iter().any(|slot| slot.0 == 0),
            "the table starts full"
        );

        reclaim(&mut keys, 10_000, 750);

        assert_eq!(
            keys.iter().filter(|slot| slot.0 != 0).count(),
            1,
            "the keys that are no longer down kept their slots"
        );
        assert!(
            keys.iter().any(|slot| slot.0 == 7 && slot.1),
            "the key that really is held was forgotten, so its release would \
             be handed to the application after being swallowed"
        );
    }
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_LSHIFT, VK_RSHIFT};

    use super::*;

    /// The repeat window of the default keyboard settings.
    const WINDOW: u32 = 750;

    fn bindings(text: &str) -> Bindings {
        Bindings::parse(text).expect("the fixture should parse")
    }

    #[test]
    fn the_hook_comes_up_and_goes_away_again() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut hotkeys = HotkeyDaemon::start(tx, bindings("alt + f13 : mochic retile\n"))
            .expect("hook installs");
        assert_eq!(hotkeys.bindings(), 1);
        hotkeys.stop();
        // A second stop must not hang or panic.
        hotkeys.stop();
    }

    #[test]
    fn a_reload_reaches_the_hook_thread() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut hotkeys = HotkeyDaemon::start(tx, bindings("alt + f13 : mochic retile\n"))
            .expect("hook installs");
        hotkeys.replace(bindings(
            "alt + f13 : mochic retile\nalt + f14 : mochic toggle-pause\n",
        ));
        assert_eq!(hotkeys.bindings(), 2);
        hotkeys.stop();
    }

    #[test]
    fn a_gate_change_is_in_force_the_moment_it_returns() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut hotkeys = HotkeyDaemon::start(tx, bindings("alt + f13 : mochic retile\n"))
            .expect("hook installs");
        assert_eq!(hotkeys.gate(), Gate::All);

        // Not "the hook thread will get to it": the next key press has to see
        // this already, whichever thread reads it.
        hotkeys.set_gate(Gate::Off);
        assert_eq!(Gate::from_usize(GATE.load(Ordering::Relaxed)), Gate::Off);
        assert_eq!(hotkeys.gate(), Gate::Off);

        hotkeys.set_gate(Gate::GameMode);
        assert_eq!(hotkeys.gate(), Gate::GameMode);
        hotkeys.stop();

        // A fresh daemon binds everything again, whatever the last one left.
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut next = HotkeyDaemon::start(tx, bindings("alt + f13 : mochic retile\n"))
            .expect("hook installs");
        assert_eq!(next.gate(), Gate::All);
        next.stop();
    }

    #[test]
    fn game_mode_admits_only_the_way_out_of_it() {
        let leave = Action::Command(mochi_client::Command::ToggleGameMode);
        let other = Action::Command(mochi_client::Command::Retile);

        assert!(Gate::All.admits(&leave) && Gate::All.admits(&other));
        assert!(Gate::GameMode.admits(&leave));
        assert!(!Gate::GameMode.admits(&other));
        assert!(!Gate::Off.admits(&leave) && !Gate::Off.admits(&other));
    }

    #[test]
    fn every_modifier_key_is_known_to_be_one() {
        for vk in [
            VK_SHIFT,
            VK_CONTROL,
            VK_MENU,
            VK_LSHIFT,
            VK_RSHIFT,
            VK_LCONTROL,
            VK_RCONTROL,
            VK_LMENU,
            VK_RMENU,
            VK_LWIN,
            VK_RWIN,
        ] {
            assert!(is_modifier(vk.0), "{vk:?} should count as a modifier");
        }
        // The keys a binding actually triggers on must not.
        for vk in [0x41u16, 0x48, 0x20, 0x7C, 0x25] {
            assert!(
                !is_modifier(vk),
                "0x{vk:02X} should not count as a modifier"
            );
        }
    }

    #[test]
    fn a_key_that_stops_being_a_hotkey_while_held_is_not_left_latched_down() {
        // The sequence that strands a key: press it while it is bound, then
        // let the binding stop matching (let go of Alt, or reload the file)
        // while it is still held. The repeats reach the application, so the
        // release has to reach it too.
        assert_eq!(record_press(0x50, true, 1_000, WINDOW), Some(true));
        assert_eq!(record_press(0x50, false, 1_030, WINDOW), Some(false));
        assert!(
            !take_press(0x50),
            "the release was swallowed for a press the application was given, \
             which leaves that key held down in it"
        );

        // And the mirror: a plain key held while Alt is pressed starts
        // matching half way through, and its release is still the application's.
        assert_eq!(record_press(0x51, false, 1_000, WINDOW), Some(true));
        assert_eq!(record_press(0x51, true, 1_030, WINDOW), Some(false));
        assert!(
            !take_press(0x51),
            "the release was swallowed after the application was given the press"
        );
    }

    #[test]
    fn a_press_that_cannot_be_recorded_is_never_swallowed() {
        // With every slot taken there is nowhere to note which way the press
        // went, so it has to be handed on: swallowing it would strand the
        // release. Sixteen keys held at once is already past what a keyboard
        // reports, so this is the safety valve, not the normal path.
        // Every one of the sixteen went down a moment ago, so nothing can be
        // reclaimed.
        for vk in 0x41..0x51u16 {
            assert_eq!(
                record_press(vk, true, 1_000, WINDOW),
                Some(true),
                "slot for {vk:#x}"
            );
        }
        assert_eq!(
            record_press(0x60, true, 1_010, WINDOW),
            None,
            "a seventeenth held key claimed a slot that does not exist"
        );
        // But when none has gone down for longer than a repeat takes, the
        // slots come back rather than wedging every binding for the life of
        // the process.
        assert_eq!(
            record_press(0x60, true, 9_000, WINDOW),
            Some(true),
            "slots left behind by a lost key-up were never reclaimed"
        );
        assert!(take_press(0x60));
    }

    #[test]
    fn a_release_with_no_recorded_press_is_handed_on() {
        // The key was held before the hook was installed. The application may
        // be holding it, so the release is owed to it.
        assert!(!take_press(0x7B));
    }

    #[test]
    fn a_swallowed_press_swallows_its_release_exactly_once() {
        assert!(!take_press(0x48));
        assert_eq!(record_press(0x48, true, 1_000, WINDOW), Some(true));
        // Auto-repeat presses the same key again before it comes up.
        assert_eq!(record_press(0x48, true, 1_030, WINDOW), Some(false));
        assert!(take_press(0x48));
        assert!(!take_press(0x48));
    }

    /// Holds `key` through five auto-repeats in `gate`: what each press did.
    fn hold(bindings: &Bindings, mode: &mut ModeState, gate: Gate, key: &str) -> Vec<Press> {
        let trigger: Trigger = key.parse().expect("the test spells its keys right");
        let mut switch_key = None;
        (0..6)
            .map(|i| decide(bindings, mode, gate, trigger, i > 0, &mut switch_key))
            .collect()
    }

    fn runs(presses: &[Press]) -> usize {
        presses
            .iter()
            .filter(|p| matches!(p, Press::Run(_)))
            .count()
    }

    #[test]
    fn a_held_toggle_runs_once_per_press() {
        let bindings = bindings(
            "alt + shift + space : toggle-float\n\
             alt + plus : toggle-maximize\n\
             alt + shift + f : toggle-monocle\n\
             pause : toggle-pause\n\
             alt + shift + g : toggle-game-mode\n\
             alt + shift + q : close\n\
             alt + enter : start notepad\n",
        );
        for key in [
            "alt + shift + space",
            "alt + plus",
            "alt + shift + f",
            "pause",
            "alt + shift + g",
            "alt + shift + q",
            "alt + enter",
        ] {
            let presses = hold(&bindings, &mut ModeState::new(), Gate::All, key);
            assert_eq!(runs(&presses), 1, "{key} ran on auto-repeat: {presses:?}");
            assert!(
                !presses.contains(&Press::Theirs),
                "a repeat of {key} reached the application"
            );
        }
        // The one key that works while the game has the keyboard.
        let presses = hold(
            &bindings,
            &mut ModeState::new(),
            Gate::GameMode,
            "alt + shift + g",
        );
        assert_eq!(runs(&presses), 1, "{presses:?}");
        // Pressed again after the release, it runs again.
        let trigger: Trigger = "alt + shift + f".parse().unwrap();
        let mut mode = ModeState::new();
        for _ in 0..2 {
            assert!(matches!(
                decide(&bindings, &mut mode, Gate::All, trigger, false, &mut None),
                Press::Run(_)
            ));
        }
    }

    #[test]
    fn a_held_focus_move_or_resize_key_keeps_repeating() {
        let bindings = bindings(
            "alt + h : focus left\n\
             alt + shift + h : move left\n\
             alt + shift + u : resize-axis horizontal decrease\n\
             alt + shift + y : resize-edge left increase\n\
             alt + tab : cycle-focus next\n\
             alt + shift + s : mode resize\n\
             mode resize {\n\
                 l : resize-axis horizontal increase\n\
                 esc : mode default\n\
             }\n",
        );
        for key in [
            "alt + h",
            "alt + shift + h",
            "alt + shift + u",
            "alt + shift + y",
            "alt + tab",
        ] {
            let presses = hold(&bindings, &mut ModeState::new(), Gate::All, key);
            assert_eq!(
                runs(&presses),
                6,
                "{key} stopped on auto-repeat: {presses:?}"
            );
        }
        // Inside a mode, too.
        let mut mode = ModeState::new();
        hold(&bindings, &mut mode, Gate::All, "alt + shift + s");
        assert_eq!(bindings.mode_name(mode.active()), "resize");
        assert_eq!(runs(&hold(&bindings, &mut mode, Gate::All, "l")), 6);
    }

    #[test]
    fn a_held_mode_key_does_not_type_in_the_new_mode() {
        let bindings = bindings(
            "alt + shift + s : mode resize\n\
             mode resize {\n\
                 l : resize-axis horizontal increase\n\
                 esc : mode default\n\
             }\n",
        );
        let mut mode = ModeState::new();
        let presses = hold(&bindings, &mut mode, Gate::All, "alt + shift + s");
        assert_eq!(runs(&presses), 1, "{presses:?}");
        assert!(
            !presses.contains(&Press::Theirs),
            "a repeat of the key that switched the mode reached the application: {presses:?}"
        );
        assert_eq!(bindings.mode_name(mode.active()), "resize");
        // A fresh press of that key is matched in the new mode as usual.
        let trigger: Trigger = "alt + shift + s".parse().unwrap();
        assert_eq!(
            decide(&bindings, &mut mode, Gate::All, trigger, false, &mut None),
            Press::Theirs
        );
    }

    #[test]
    fn only_a_key_down_since_its_recorded_press_is_a_repeat() {
        assert!(
            !is_repeat(0x46, 1_000, WINDOW),
            "a first press read as a repeat"
        );
        assert_eq!(record_press(0x46, true, 1_000, WINDOW), Some(true));
        assert!(is_repeat(0x46, 1_030, WINDOW));
        assert!(take_press(0x46));
        assert!(!is_repeat(0x46, 1_060, WINDOW));
        // Its release went to the secure desktop and the slot stayed behind.
        assert_eq!(record_press(0x46, true, 2_000, WINDOW), Some(true));
        forget_presses();
        assert!(
            !is_repeat(0x46, 2_030, WINDOW),
            "a fresh press after a lost release read as a repeat"
        );
    }

    /// One key down at `time` the way `keyboard_hook` takes it.
    fn swallowed_down(
        bindings: &Bindings,
        mode: &mut ModeState,
        trigger: Trigger,
        time: u32,
    ) -> Press {
        let vk = trigger.key.vk();
        let repeat = is_repeat(vk, time, WINDOW);
        let mut switch_key = SWITCH_KEY.get();
        let decided = decide(bindings, mode, Gate::All, trigger, repeat, &mut switch_key);
        SWITCH_KEY.set(switch_key);
        record_press(vk, decided != Press::Theirs, time, WINDOW);
        decided
    }

    #[test]
    fn a_held_toggle_runs_once_while_its_swallowed_key_reads_up() {
        // The hook swallows a bound press, so Windows never marks that key down.
        let bindings = bindings("alt + shift + f24 : toggle-float\n");
        let trigger: Trigger = "alt + shift + f24".parse().unwrap();
        let mut mode = ModeState::new();
        let presses: Vec<Press> = [1_000, 1_500, 1_533, 1_566, 1_600, 1_633]
            .into_iter()
            .map(|time| swallowed_down(&bindings, &mut mode, trigger, time))
            .collect();
        assert_eq!(
            runs(&presses),
            1,
            "toggle-float ran on auto-repeat: {presses:?}"
        );
        assert!(take_press(trigger.key.vk()));
        // Pressed again after the release, it runs again.
        assert!(matches!(
            swallowed_down(&bindings, &mut mode, trigger, 1_700),
            Press::Run(_)
        ));
        assert!(take_press(trigger.key.vk()));
    }

    #[test]
    fn a_press_after_a_lost_release_runs() {
        // A release that never arrives leaves the slot behind. The next real
        // press comes long after any repeat would have, so it is a press.
        let bindings = bindings("alt + shift + f24 : toggle-float\n");
        let trigger: Trigger = "alt + shift + f24".parse().unwrap();
        let mut mode = ModeState::new();
        for times in [[1_000, 1_030, 9_000], [u32::MAX - 10, 20, 5_000]] {
            forget_presses();
            let presses: Vec<Press> = times
                .into_iter()
                .map(|time| swallowed_down(&bindings, &mut mode, trigger, time))
                .collect();
            assert!(matches!(presses[0], Press::Run(_)), "{presses:?}");
            assert_eq!(presses[1], Press::Held, "{presses:?}");
            assert!(
                matches!(presses[2], Press::Run(_)),
                "a press after a lost release was held as a repeat: {presses:?}"
            );
        }
    }

    #[test]
    fn a_passed_key_that_starts_matching_while_held_gets_its_release() {
        let bindings = bindings(
            "alt + j : focus down\n\
             alt + k : focus up\n\
             alt + shift + s : mode resize\n\
             mode resize {\n\
                 l : resize-axis horizontal increase\n\
                 esc : mode default\n\
             }\n",
        );
        let down = |mode: &mut ModeState, key: &str, time| {
            swallowed_down(&bindings, mode, key.parse().unwrap(), time)
        };
        let vk = |key: &str| key.parse::<Trigger>().unwrap().key.vk();

        // j held and typed, then Alt goes down and its repeats are alt + j.
        let mut mode = ModeState::new();
        assert_eq!(down(&mut mode, "j", 1_000), Press::Theirs);
        assert_eq!(down(&mut mode, "j", 1_500), Press::Theirs);
        assert!(matches!(down(&mut mode, "alt + j", 1_533), Press::Run(_)));
        assert!(matches!(down(&mut mode, "alt + j", 1_566), Press::Run(_)));
        assert!(
            !take_press(vk("j")),
            "j was left held down in the application"
        );

        // Two keys at once, both typed and then both matching.
        assert_eq!(down(&mut mode, "j", 2_000), Press::Theirs);
        assert_eq!(down(&mut mode, "k", 2_010), Press::Theirs);
        assert!(matches!(down(&mut mode, "alt + j", 2_500), Press::Run(_)));
        assert!(matches!(down(&mut mode, "alt + k", 2_510), Press::Run(_)));
        assert!(
            !take_press(vk("k")),
            "k was left held down in the application"
        );
        assert!(
            !take_press(vk("j")),
            "j was left held down in the application"
        );

        // l held and typed, then a hotkey enters a mode that binds l.
        assert_eq!(down(&mut mode, "l", 3_000), Press::Theirs);
        assert!(matches!(
            down(&mut mode, "alt + shift + s", 3_100),
            Press::Run(_)
        ));
        assert_eq!(bindings.mode_name(mode.active()), "resize");
        assert!(matches!(down(&mut mode, "l", 3_500), Press::Run(_)));
        assert!(
            !take_press(vk("l")),
            "l was left held down in the application"
        );
        assert!(
            take_press(vk("s")),
            "the key that switched the mode was swallowed"
        );

        // A key swallowed from its first press keeps its release swallowed.
        let mut mode = ModeState::new();
        assert!(matches!(down(&mut mode, "alt + j", 4_000), Press::Run(_)));
        assert!(matches!(down(&mut mode, "alt + j", 4_500), Press::Run(_)));
        assert!(take_press(vk("j")));
    }

    #[test]
    fn a_release_stays_swallowed_only_while_every_press_was() {
        // A fresh press decides alone, whatever a lost release left behind.
        assert!(still_swallowed(false, true, false));
        assert!(!still_swallowed(true, false, false));
        // A repeat can only hand the release to the application, never take it back.
        assert!(still_swallowed(true, true, true));
        assert!(!still_swallowed(true, false, true));
        assert!(!still_swallowed(false, true, true));
        assert!(!still_swallowed(false, false, true));
    }

    #[test]
    fn a_held_key_keeps_its_slot_when_the_table_is_full() {
        // Fifteen slots left behind by lost releases, then a bound key held
        // down. Windows reads that key as up because its presses are swallowed.
        for vk in 0x41..0x50u16 {
            assert_eq!(record_press(vk, false, 0, WINDOW), Some(true));
        }
        let bindings = bindings("alt + shift + f24 : toggle-float\n");
        let trigger: Trigger = "alt + shift + f24".parse().unwrap();
        let mut mode = ModeState::new();
        assert!(matches!(
            swallowed_down(&bindings, &mut mode, trigger, 10_000),
            Press::Run(_)
        ));
        // Another key finds the table full and frees what is stale.
        assert_eq!(record_press(0x60, false, 10_020, WINDOW), Some(true));
        assert_eq!(
            swallowed_down(&bindings, &mut mode, trigger, 10_050),
            Press::Held,
            "the held key lost its slot, so its repeat ran again"
        );
        assert!(take_press(trigger.key.vk()));
    }

    #[test]
    fn the_repeat_window_covers_every_keyboard_setting() {
        for delay in 0..=3 {
            for speed in 0..=31 {
                let window = repeat_window_for(delay, speed);
                // The delay before the first repeat, and the time between
                // repeats at 2.5 to 30 a second.
                let period = 1000.0 / (2.5 + f64::from(speed) * 27.5 / 31.0);
                assert!(window > (delay + 1) * 250, "{delay} {speed} {window}");
                assert!(f64::from(window) > period, "{delay} {speed} {window}");
            }
        }
        assert_eq!(repeat_window_for(99, 99), repeat_window_for(3, 31));
        assert!(repeat_window() >= repeat_window_for(0, 31));
    }

    #[test]
    fn only_the_modifiers_that_open_a_menu_are_masked() {
        let none = Modifiers::default();
        assert!(!opens_a_menu(none));
        assert!(!opens_a_menu(Modifiers { ctrl: true, ..none }));
        assert!(!opens_a_menu(Modifiers {
            shift: true,
            ..none
        }));
        // Alt is the measured one, Win is the Start menu.
        assert!(opens_a_menu(Modifiers { alt: true, ..none }));
        assert!(opens_a_menu(Modifiers { win: true, ..none }));
    }

    #[test]
    fn the_masking_key_can_never_come_back_as_a_binding() {
        // Two independent reasons, and either one alone would be enough.
        // The tag: a marked event leaves the hook at the first line.
        assert_eq!(MASK_TAG, 0x4D4F_4348);
        // The key: a modifier is never a trigger, so it is never swallowed.
        assert!(is_modifier(MASK_KEY));
        assert_eq!(MASK_KEY, VK_CONTROL.0);
    }

    #[test]
    fn the_gate_survives_a_round_trip_through_a_message() {
        for gate in [Gate::All, Gate::GameMode, Gate::Off] {
            assert_eq!(Gate::from_usize(gate.as_usize()), gate);
        }
    }

    #[test]
    fn keys_the_hook_never_heard_get_it_installed_again() {
        let mut watch = HookWatch::new();
        watch.hook_called(10_000);
        assert!(!watch.raw_key(10_002), "the hook heard this one");

        // Windows drops the hook. The keys keep coming in through raw input
        // and nothing calls the hook any more.
        assert!(
            !watch.raw_key(40_000),
            "one key alone could still be answered"
        );
        assert!(
            !watch.raw_key(40_000 + HOOK_TIMEOUT_MS),
            "still inside the window"
        );
        assert!(
            watch.raw_key(40_001 + HOOK_TIMEOUT_MS),
            "a key past the window with no hook call means the hook is gone"
        );

        // A press long after the last one, with the hook gone since then, is
        // found on its very first key.
        let mut watch = HookWatch::new();
        watch.hook_called(10_000);
        assert!(!watch.raw_key(10_001));
        assert!(!watch.raw_key(20_000));
        assert!(watch.raw_key(90_000), "the next press finds it at once");
    }

    #[test]
    fn a_live_hook_is_never_installed_again_whichever_arrives_first() {
        let mut watch = HookWatch::new();
        // Long pauses between keys, and both orders of hook call and raw key,
        // with the hook's time stamp a little before and a little after.
        let mut time = 5_000u32;
        for round in 0..50u32 {
            time = time.wrapping_add(7_000 + round * 13);
            if round % 2 == 0 {
                watch.hook_called(time);
                assert!(!watch.raw_key(time + 3));
            } else {
                assert!(!watch.raw_key(time));
                watch.hook_called(time + 2);
            }
        }
        // Across the wrap of the tick count.
        watch.hook_called(u32::MAX - 1);
        assert!(!watch.raw_key(4));
        assert!(
            !watch.raw_key(u32::MAX - 3),
            "a raw key stamped before its hook call"
        );
    }

    #[test]
    fn a_hook_that_stays_deaf_is_installed_again_once_per_window_in_front() {
        // Windows withholds keys from the hook while an elevated window is in
        // front. Reinstalling on every key there would change nothing.
        let mut watch = HookWatch::new();
        assert!(!watch.raw_key(1_000));
        assert!(watch.raw_key(3_000));
        assert!(!watch.raw_key(9_000));
        assert!(!watch.raw_key(20_000), "asked once already");

        watch.foreground_changed();
        assert!(
            watch.raw_key(30_000),
            "a new window in front allows one more"
        );

        // A hook call means the reinstall worked, and a later loss counts again.
        watch.hook_called(31_000);
        assert!(!watch.raw_key(31_001));
        assert!(!watch.raw_key(50_000));
        assert!(watch.raw_key(60_000));
    }

    #[test]
    fn a_chord_that_already_holds_ctrl_is_not_masked() {
        // The mask injects a Ctrl down and a Ctrl UP so the application sees
        // something between the modifier going down and coming up. When the
        // user is already holding Ctrl, that injected release tells the
        // application the modifier is up while their finger is still on it,
        // and it manufactures the Ctrl+Shift chord Windows reads as "switch
        // keyboard layout". A real Ctrl in the chord is already the something
        // the mask is there to provide.
        let alt = Modifiers {
            alt: true,
            ctrl: false,
            shift: false,
            win: false,
        };
        let alt_shift = Modifiers { shift: true, ..alt };
        let ctrl_alt = Modifiers { ctrl: true, ..alt };
        let win = Modifiers {
            alt: false,
            ctrl: false,
            shift: false,
            win: true,
        };
        let win_ctrl = Modifiers { ctrl: true, ..win };
        let plain = Modifiers {
            alt: false,
            ctrl: false,
            shift: false,
            win: false,
        };

        assert!(opens_a_menu(alt), "alt alone still opens the menu bar");
        assert!(opens_a_menu(alt_shift), "and so does alt with shift");
        assert!(opens_a_menu(win), "the win key opens the start menu");
        assert!(!opens_a_menu(ctrl_alt), "ctrl is already in this chord");
        assert!(!opens_a_menu(win_ctrl), "and in this one");
        assert!(!opens_a_menu(plain), "nothing to mask without a modifier");
    }
}
