//! The install and the uninstall, step by step, in the order scripts\install.ps1
//! takes them.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::plan::{self, Layout, Mode, Options, RunAction};
use crate::win;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const DOWNLOAD: &str = "https://portfolio-izanagi.vercel.app/projects/mochi";
const WAY_OUT: &str = "Pause (or alt + f12) turns tiling off and on, alt + shift + e stops Mochi and brings every window back on screen.";
const RUN_BACKUP: &str = "RunBackup_Mochi";

struct Payload {
    mochi: &'static [u8],
    mochic: &'static [u8],
}

#[cfg(payload)]
fn payload() -> Option<Payload> {
    Some(Payload {
        mochi: include_bytes!(env!("MOCHI_SETUP_MOCHI")),
        mochic: include_bytes!(env!("MOCHI_SETUP_MOCHIC")),
    })
}

#[cfg(not(payload))]
fn payload() -> Option<Payload> {
    None
}

pub fn run() -> i32 {
    let options = match plan::parse_args(std::env::args_os().skip(1)) {
        Ok(options) => options,
        Err(message) => {
            if !plan::asks_for_quiet(std::env::args_os().skip(1)) {
                win::tell("Mochi Setup cannot run like this", &message, true);
            }
            return 2;
        }
    };
    // A second double click while the first setup is busy: that one is
    // already on screen. A script, though, must not read this as done.
    if !win::first_instance() {
        return i32::from(options.quiet);
    }
    let Some(layout) = layout() else {
        return fail(
            options,
            "Mochi could not be set up",
            "Windows did not say where this user's programs go.",
        );
    };
    match options.mode {
        Mode::Install => install(options, &layout),
        Mode::Uninstall => uninstall(options, &layout),
    }
}

fn layout() -> Option<Layout> {
    let set = |name: &str| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let local = set("LOCALAPPDATA")?;
    let profile = set("USERPROFILE")?;
    let programs = win::start_menu_programs().or_else(|| {
        set("APPDATA").map(|roaming| roaming.join(r"Microsoft\Windows\Start Menu\Programs"))
    })?;
    Some(Layout::new(&local, &programs, &profile))
}

fn fail(options: Options, instruction: &str, content: &str) -> i32 {
    if !options.quiet {
        win::tell(instruction, content, true);
    }
    1
}

fn expand(text: &str) -> String {
    plan::expand_vars(text, &|name| std::env::var(name).ok())
}

fn install(options: Options, layout: &Layout) -> i32 {
    let Some(payload) = payload() else {
        return fail(
            options,
            "This Mochi Setup has no Mochi inside",
            &format!(
                "It was built without the Mochi program files. Download Mochi-Setup.exe from {DOWNLOAD}"
            ),
        );
    };
    if !options.quiet && !win::ask("Install Mochi?", WAY_OUT, "Install") {
        return 0;
    }

    // A running mochi.exe cannot be replaced, and asking it to stop puts
    // every window it was hiding back first. The lock keeps a watchdog from
    // starting it again between the stop and the copy.
    let Ok(lock) = hold_install_lock(&layout.bin) else {
        return fail(
            options,
            "Another Mochi install is running",
            &format!(
                "Let the install in {} finish, then open Mochi-Setup.exe again.",
                layout.bin.display()
            ),
        );
    };
    if plan::holds_on(&win::mochic_command_lines()) {
        return fail(options, "Mochi is in use", plan::MOCHIC_IN_USE);
    }
    let ran = win::mochi_running();
    let done = stop_mochi(layout, Some(&payload), "open Mochi-Setup.exe again")
        .map_err(|message| ("Mochi is still running", message))
        .and_then(|()| {
            put_binaries(&layout.bin, &payload)
                .map_err(|message| ("Mochi could not be installed", message))
        });
    // Before anything is started: `mochic start` refuses while it is held.
    drop(lock);
    if let Err((instruction, message)) = done {
        return fail(options, instruction, &start_again(ran, layout, message));
    }

    let mut problems = Vec::new();
    let mut note = |result: Result<(), String>| {
        if let Err(message) = result {
            problems.push(message);
        }
    };
    let current = std::env::current_exe().ok();
    note(keep_setup_copy(layout, current.as_deref()));
    // An older install in a folder the user named would come first on the
    // PATH and answer to mochic in place of this one, and once the record
    // below names this folder nothing would find it again.
    for problem in remove_other_install(layout) {
        note(Err(problem));
    }
    note(add_to_path(&layout.bin));
    note(quickstart(layout));
    note(win::write_text(
        plan::STATE_KEY,
        "InstallRoot",
        &layout.root.display().to_string(),
        false,
    ));
    note(register_autostart(layout));
    note(repoint_watchdog(layout));
    for shortcut in layout.shortcuts() {
        note(win::create_shortcut(
            &shortcut,
            &layout.mochic(),
            &layout.mochi(),
        ));
    }
    let size = (payload.mochi.len() + payload.mochic.len()) as u64
        + current
            .as_deref()
            .and_then(|exe| std::fs::metadata(exe).ok())
            .map_or(0, |meta| meta.len());
    note(write_uninstall_entry(layout, size));
    let started = start_mochi(layout);

    if options.quiet {
        return i32::from(started.is_err() || !problems.is_empty());
    }
    match started {
        Ok(None) if problems.is_empty() => {
            win::tell("Mochi is running", RUNNING, false);
            0
        }
        Ok(Some(warning)) if problems.is_empty() => {
            win::tell("Mochi is running without your settings", &warning, true);
            0
        }
        Ok(warning) => {
            problems.extend(warning);
            win::tell(
                "Mochi is running, with a few things left undone",
                &problems.join("\n"),
                true,
            );
            1
        }
        Err(message) => {
            problems.push(message);
            problems.push("Open Mochi from the Start menu to try again.".into());
            win::tell(
                "Mochi is installed but did not start",
                &problems.join("\n"),
                true,
            );
            1
        }
    }
}

fn uninstall(options: Options, layout: &Layout) -> i32 {
    if !options.quiet
        && !win::ask(
            "Remove Mochi?",
            "Every window comes back on screen. Your mochi.json and hotkeys stay where they are.",
            "Remove",
        )
    {
        return 0;
    }

    if plan::holds_on(&win::mochic_command_lines()) {
        return fail(options, "Mochi is in use", plan::MOCHIC_IN_USE);
    }
    // Before anything is touched, so that a refusal leaves Mochi as it was.
    let mut left_hidden = match give_windows_back(layout) {
        Ok(closing) => closing,
        Err(message) => return fail(options, "Mochi is not removed", &message),
    };

    let mut problems = Vec::new();
    let mut note = |result: Result<(), String>| {
        if let Err(message) = result {
            problems.push(message);
        }
    };
    // The lock keeps the watchdog from bringing Mochi back while it stops. The
    // login start and the watchdog go after that, so that an uninstall that
    // gives up leaves both.
    const LET_IT_FINISH: &str = "Let it finish, then uninstall Mochi again.";
    let Ok(mut lock) = hold_install_lock(&installed(layout).bin) else {
        return fail(options, "A Mochi install is running", LET_IT_FINISH);
    };
    let ran = win::mochi_running();
    let mut stopped = stop_mochi(layout, payload().as_ref(), "uninstall Mochi again");
    // One that hung and was ended by hand gave no window back. Mochi does not
    // start while the lock is held.
    if ran && stopped.is_ok() {
        drop(lock);
        left_hidden = match give_windows_back(layout) {
            Ok(closing) => closing,
            Err(message) => {
                let message = start_again(ran, layout, message);
                return fail(options, "Mochi is not removed", &message);
            }
        };
        let Ok(again) = hold_install_lock(&installed(layout).bin) else {
            let message = start_again(ran, layout, LET_IT_FINISH.into());
            return fail(options, "A Mochi install is running", &message);
        };
        lock = again;
        stopped = stop_mochi(layout, payload().as_ref(), "uninstall Mochi again");
    }
    if let Err(message) = stopped {
        drop(lock);
        let message = start_again(ran, layout, message);
        return fail(options, "Mochi is still running", &message);
    }
    note(unregister_autostart());
    remove_watchdog();
    drop(lock);
    for shortcut in layout.shortcuts() {
        note(remove_file(&shortcut.path));
    }
    note(remove_from_path(&layout.bin));
    for problem in remove_other_install(layout) {
        note(Err(problem));
    }
    note(win::delete_key(plan::UNINSTALL_KEY));
    note(win::delete_value(plan::STATE_KEY, "InstallRoot"));
    if win::key_is_empty(plan::STATE_KEY) {
        note(win::delete_key(plan::STATE_KEY));
    }

    let current = std::env::current_exe().unwrap_or_default();
    let removal = plan::removal(layout, &current);
    for file in &removal.files {
        note(remove_file(file));
    }
    for dir in &removal.dirs {
        // Only an empty folder goes: anything the user put there stays.
        let _ = std::fs::remove_dir(dir);
    }
    let code = i32::from(!problems.is_empty());
    if !options.quiet {
        let hidden = left_hidden;
        if problems.is_empty() {
            let kept = "Your mochi.json and hotkeys are still in your user folder.".to_owned();
            let lines: Vec<String> = hidden.into_iter().chain([kept]).collect();
            win::tell("Mochi is removed", &lines.join("\n"), false);
        } else {
            problems.extend(hidden);
            win::tell(
                "Mochi is removed, with a few things left behind",
                &problems.join("\n"),
                true,
            );
        }
    }
    // Last of all, after the dialog: the cleanup waits only a moment for this
    // process to exit.
    if let Some(file) = &removal.after_exit
        && let Some(args) = plan::cleanup_after_exit(file, &layout.root)
    {
        let _ = win::spawn_cmd(&args);
    }
    code
}

/// Has the windows a dead Mochi left hidden brought back, by starting Mochi
/// and stopping it again. Mochi is the only one that can undo a cloak.
///
/// Answers the closing words about windows that are not back, if there are any,
/// and an error when nothing may be removed.
fn give_windows_back(layout: &Layout) -> Result<Option<String>, String> {
    let installed = installed(layout);
    let before = off_screen_record();
    let there = installed.mochi().is_file() && installed.mochic().is_file();
    match plan::give_back(win::mochi_running(), there, &before, owed(&before)) {
        plan::GiveBack::Nothing => return Ok(None),
        plan::GiveBack::Refuse => return Err(plan::WINDOWS_STILL_HIDDEN.to_owned()),
        plan::GiveBack::StartAndStop => {}
    }
    let mochic = installed.mochic();
    let answers = || matches!(win::run_hidden(&mochic, &["state"]), Ok((0, _)));
    let started =
        start_mochi(&installed).is_ok() && win::wait_for(Duration::from_secs(10), answers);
    stop_mochi(&installed, payload().as_ref(), "uninstall Mochi again")?;
    if !started {
        return match plan::not_started(&before, owed(&before)) {
            plan::NotStarted::GoOn => Ok(None),
            plan::NotStarted::GoOnUnsure => Ok(Some(plan::MAYBE_HIDDEN.to_owned())),
            plan::NotStarted::Refuse => Err(plan::MOCHI_DID_NOT_START.to_owned()),
        };
    }
    // A window whose program was slow to answer comes back a moment later.
    if !win::wait_for(Duration::from_secs(2), || {
        owed(&off_screen_record()).hidden == 0
    }) {
        return Err(plan::WINDOWS_STILL_HIDDEN.to_owned());
    }
    let titles: Vec<String> = recorded_windows(&before)
        .into_iter()
        .filter(|(entry, window)| entry.off_screen && window.hidden)
        .map(|(_, window)| window.title)
        .collect();
    Ok(plan::given_back(&before, &titles))
}

/// The windows of the record that still exist, as they are right now.
fn recorded_windows(record: &plan::Record) -> Vec<(plan::Recorded, win::Window)> {
    let plan::Record::Entries(entries) = record else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| Some((entry.clone(), win::window(entry.hwnd)?)))
        .filter(|(entry, window)| plan::is_recorded(entry, window.pid, &window.class))
        .collect()
}

fn owed(record: &plan::Record) -> plan::Owed {
    let windows = recorded_windows(record);
    plan::Owed {
        living: windows.len(),
        hidden: windows
            .iter()
            .filter(|(entry, window)| entry.off_screen && window.hidden)
            .count(),
    }
}

fn off_screen_record() -> plan::Record {
    let local = std::env::var_os("LOCALAPPDATA")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let path = plan::record_path(local.as_deref(), &std::env::temp_dir());
    match std::fs::read(path) {
        Ok(bytes) => plan::read_record(&bytes),
        Err(e) if e.kind() == ErrorKind::NotFound => plan::Record::Entries(Vec::new()),
        Err(_) => plan::Record::Damaged,
    }
}

/// The layout with the folder Mochi is really in, which install.ps1 may have
/// been told.
fn installed(layout: &Layout) -> Layout {
    let mut installed = layout.clone();
    if !installed.mochi().is_file()
        && let Some(bin) = other_bin(layout)
    {
        installed.bin = bin;
    }
    installed
}

/// Starts the Mochi that ran before a setup that gave up. Answers why it gave
/// up, and says so when Mochi did not come back. The install lock has to be
/// let go of first.
fn start_again(ran: bool, layout: &Layout, message: String) -> String {
    if ran && !win::mochi_running() && start_mochi(&installed(layout)).is_err() {
        return format!("{message}\nMochi is stopped now. Open it from the Start menu.");
    }
    message
}

/// Asks a running Mochi to stop and waits until it has. The installed mochic
/// speaks the running daemon's protocol best; the one inside this setup is
/// the fallback when there is none.
fn stop_mochi(layout: &Layout, payload: Option<&Payload>, retry: &str) -> Result<(), String> {
    let mut temp = None;
    if win::mochi_running() {
        temp = ask_to_stop(layout, payload);
    }
    // A mochic that was talking to the daemon, a subscriber or the watchdog's
    // start, notices a moment later that it is gone. Its file cannot be
    // replaced before it has.
    let stopped = win::wait_for(Duration::from_secs(10), || !win::any_mochi_running());
    if let Some(dir) = temp {
        let _ = std::fs::remove_dir_all(dir);
    }
    if stopped {
        Ok(())
    } else {
        Err(format!(
            "Press alt + shift + e to stop it, close anything else that uses mochic, then {retry}."
        ))
    }
}

/// Sends the stop and returns the temporary folder it used, if any.
fn ask_to_stop(layout: &Layout, payload: Option<&Payload>) -> Option<PathBuf> {
    let mut temp = None;
    let mochic = if layout.mochic().is_file() {
        layout.mochic()
    } else if let Some(payload) = payload {
        let dir = std::env::temp_dir().join(format!("mochi-setup-{}", std::process::id()));
        let path = dir.join("mochic.exe");
        if std::fs::create_dir_all(&dir)
            .and_then(|()| std::fs::write(&path, payload.mochic))
            .is_ok()
        {
            temp = Some(dir);
        }
        path
    } else {
        PathBuf::new()
    };
    let _ = win::run_hidden(&mochic, &["stop"]);
    temp
}

/// Another install holds the lock in the bin folder.
struct InstallBusy;

/// Opens the install lock in `bin`, shared with nobody and deleted with its
/// last handle, so a setup that dies leaves nothing behind. None on a first
/// install, where no mochic is there to start anything yet, and
/// [`InstallBusy`] while install.ps1 or another setup holds it.
fn hold_install_lock(bin: &Path) -> Result<Option<std::fs::File>, InstallBusy> {
    use std::os::windows::fs::OpenOptionsExt;
    // `FILE_FLAG_DELETE_ON_CLOSE`.
    const DELETE_ON_CLOSE: u32 = 0x0400_0000;
    // `ERROR_SHARING_VIOLATION`: install.ps1 or another setup has it open.
    const SHARING_VIOLATION: i32 = 32;
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .custom_flags(DELETE_ON_CLOSE)
        .open(bin.join(plan::INSTALL_LOCK))
    {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.raw_os_error() == Some(SHARING_VIOLATION) => Err(InstallBusy),
        Err(_) => Ok(None),
    }
}

/// Both files are written next to their places first, then the old ones are
/// moved aside and the new ones moved in. A step that fails puts the old ones
/// back, so a full disk or a file another program holds never leaves a new
/// mochi.exe beside an old mochic.exe.
fn put_binaries(bin: &Path, payload: &Payload) -> Result<(), String> {
    std::fs::create_dir_all(bin)
        .map_err(|e| plan::could_not(&format!("create {}", bin.display()), &plan::io_reason(&e)))?;
    let files = [("mochi.exe", payload.mochi), ("mochic.exe", payload.mochic)];
    let staged = |name: &str| bin.join(format!("{name}.new"));
    let aside = |name: &str| bin.join(format!("{name}.old"));
    let mut moved = Vec::new();
    let mut placed = Vec::new();
    let undo = |moved: &[&str], placed: &[&str]| {
        for name in placed.iter().filter(|name| !moved.contains(name)) {
            let _ = std::fs::remove_file(bin.join(name));
        }
        for name in moved {
            let _ = std::fs::rename(aside(name), bin.join(name));
        }
        for (name, _) in files {
            let _ = std::fs::remove_file(staged(name));
        }
    };
    for (name, bytes) in files {
        if let Err(e) = std::fs::write(staged(name), bytes) {
            undo(&moved, &placed);
            return Err(plan::could_not(
                &format!("write {}", bin.join(name).display()),
                &plan::io_reason(&e),
            ));
        }
    }
    for (name, _) in files {
        // One left by an earlier setup that could not remove it.
        let _ = std::fs::remove_file(aside(name));
        match std::fs::rename(bin.join(name), aside(name)) {
            Ok(()) => moved.push(name),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                undo(&moved, &placed);
                return Err(plan::could_not(
                    &format!("replace {}", bin.join(name).display()),
                    &plan::io_reason(&e),
                ));
            }
        }
    }
    for (name, _) in files {
        if let Err(e) = std::fs::rename(staged(name), bin.join(name)) {
            undo(&moved, &placed);
            return Err(plan::could_not(
                &format!("replace {}", bin.join(name).display()),
                &plan::io_reason(&e),
            ));
        }
        placed.push(name);
    }
    for name in moved {
        let _ = std::fs::remove_file(aside(name));
    }
    Ok(())
}

/// A copy of this setup in the install folder is what Apps & features runs
/// to remove Mochi later.
fn keep_setup_copy(layout: &Layout, current: Option<&Path>) -> Result<(), String> {
    let Some(current) = current else {
        return Err(
            "Setup could not find its own file, so Mochi cannot be removed from Settings, Apps."
                .into(),
        );
    };
    if plan::same_path(current, &layout.setup_copy) {
        return Ok(());
    }
    std::fs::copy(current, &layout.setup_copy)
        .map(drop)
        .map_err(|e| {
            plan::could_not(
                &format!("copy the uninstaller to {}", layout.setup_copy.display()),
                &plan::io_reason(&e),
            )
        })
}

fn add_to_path(dir: &Path) -> Result<(), String> {
    // A user without a PATH value gets one of the kind Windows itself writes.
    let (raw, expandable) = win::read_text(plan::ENV_KEY, "Path")?.unwrap_or((String::new(), true));
    if let Some(updated) = plan::path_with(&raw, &dir.display().to_string(), &expand) {
        win::write_text(plan::ENV_KEY, "Path", &updated, expandable)?;
        win::announce_environment_change();
    }
    Ok(())
}

fn remove_from_path(dir: &Path) -> Result<(), String> {
    let Some((raw, expandable)) = win::read_text(plan::ENV_KEY, "Path")? else {
        return Ok(());
    };
    if let Some(updated) = plan::path_without(&raw, &dir.display().to_string(), &expand) {
        win::write_text(plan::ENV_KEY, "Path", &updated, expandable)?;
        win::announce_environment_change();
    }
    Ok(())
}

fn quickstart(layout: &Layout) -> Result<(), String> {
    if !plan::needs_quickstart(
        layout.config.exists(),
        layout.hotkeys.exists(),
        layout.legacy_hotkeys.exists(),
    ) {
        return Ok(());
    }
    match win::run_hidden(&layout.mochic(), &["quickstart"]) {
        Ok((0, _)) => Ok(()),
        Ok((_, said)) => Err(plan::mochic_failed(
            plan::MochicStep::Quickstart,
            &said,
            &layout.log_dir,
        )),
        Err(e) => Err(plan::could_not(
            "write the default settings",
            &plan::io_reason(&e),
        )),
    }
}

fn register_autostart(layout: &Layout) -> Result<(), String> {
    let wanted = plan::autostart_command(&layout.mochic());
    let current = win::read_text(plan::RUN_KEY, plan::RUN_VALUE)?.map(|(value, _)| value);
    match plan::run_action(current.as_deref(), &wanted) {
        RunAction::Write => win::write_text(plan::RUN_KEY, plan::RUN_VALUE, &wanted, false),
        RunAction::AlreadyThere => Ok(()),
        RunAction::LeaveAlone => {
            Err("Another program starts at login under the name Mochi, so Mochi does not start with Windows.".into())
        }
    }
}

/// Removes the Run value when it runs mochic, and puts back the value
/// scripts\autostart.ps1 -Enable saved when it replaced one.
fn unregister_autostart() -> Result<(), String> {
    let current = win::read_text(plan::RUN_KEY, plan::RUN_VALUE)?.map(|(value, _)| value);
    let saved = match &current {
        Some(value) if plan::runs_mochic(value) => win::read_text(plan::STATE_KEY, RUN_BACKUP)?,
        _ => None,
    };
    let kind_name = format!("{RUN_BACKUP}_Kind");
    for step in plan::run_removal(current.as_deref(), saved.is_some()) {
        match step {
            plan::RunStep::Remove => win::delete_value(plan::RUN_KEY, plan::RUN_VALUE)?,
            plan::RunStep::PutBack => {
                let Some((saved, _)) = &saved else { continue };
                let expandable = win::read_text(plan::STATE_KEY, &kind_name)?
                    .is_some_and(|(kind, _)| kind == "ExpandString");
                win::write_text(plan::RUN_KEY, plan::RUN_VALUE, saved, expandable)?;
                win::delete_value(plan::STATE_KEY, RUN_BACKUP)?;
                win::delete_value(plan::STATE_KEY, &kind_name)?;
            }
        }
    }
    Ok(())
}

/// Whether scripts\autostart.ps1 -Watchdog registered its task.
fn has_watchdog(schtasks: &Path) -> bool {
    matches!(
        win::run_hidden(schtasks, &["/query", "/tn", plan::WATCHDOG_TASK]),
        Ok((0, _))
    )
}

/// The task names a mochic by its path, and the one in another folder may just
/// have been removed.
fn repoint_watchdog(layout: &Layout) -> Result<(), String> {
    let system = win::system32();
    if !has_watchdog(&system.join("schtasks.exe")) {
        return Ok(());
    }
    let powershell = system.join(r"WindowsPowerShell\v1.0\powershell.exe");
    let script = plan::repoint_watchdog(&layout.mochic());
    let args = ["-NoProfile", "-NonInteractive", "-Command", &script];
    if matches!(win::run_hidden(&powershell, &args), Ok((0, _))) {
        return Ok(());
    }
    Err(format!(
        "The task {} could not be changed, so it may not start Mochi again after a crash.",
        plan::WATCHDOG_TASK
    ))
}

/// Left behind, the task would try to start a deleted mochic every five
/// minutes.
fn remove_watchdog() {
    let schtasks = win::system32().join("schtasks.exe");
    if has_watchdog(&schtasks) {
        let _ = win::run_hidden(&schtasks, &["/delete", "/tn", plan::WATCHDOG_TASK, "/f"]);
    }
}

fn write_uninstall_entry(layout: &Layout, size: u64) -> Result<(), String> {
    for (name, value) in plan::uninstall_entry(layout, VERSION, size) {
        win::write_value(plan::UNINSTALL_KEY, name, &value)?;
    }
    Ok(())
}

fn remove_file(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(plan::could_not(
            &format!("remove {}", path.display()),
            &plan::io_reason(&e),
        )),
    }
}

/// Starts Mochi. Answers what `mochic start` warned about, if anything.
fn start_mochi(layout: &Layout) -> Result<Option<String>, String> {
    if win::is_elevated() {
        // Mochi must not inherit administrator rights, and Explorer opens the
        // Start menu entry at the user's normal ones.
        if !layout.shortcut.is_file() {
            return Err(
                "Setup runs as administrator and has no Start menu entry to start Mochi through."
                    .into(),
            );
        }
        win::open_with_explorer(&layout.shortcut)
            .map_err(|e| plan::could_not("start Mochi", &plan::io_reason(&e)))?;
        return if win::wait_for(Duration::from_secs(10), win::mochi_running) {
            Ok(None)
        } else {
            Err("Mochi did not come up within 10 seconds.".into())
        };
    }
    match win::run_hidden(&layout.mochic(), &["start"]) {
        Ok((0, said)) => Ok(plan::start_warning(&said)),
        Ok((_, said)) => Err(plan::mochic_failed(
            plan::MochicStep::Start,
            &said,
            &layout.log_dir,
        )),
        Err(e) => Err(plan::could_not("start Mochi", &plan::io_reason(&e))),
    }
}

/// An install scripts\install.ps1 made in a folder the user named: its
/// binaries, its bin folder when that is empty, and its PATH entry go. The
/// folder itself stays, as the script leaves it.
fn remove_other_install(layout: &Layout) -> Vec<String> {
    let Some(bin) = other_bin(layout) else {
        return Vec::new();
    };
    let mut problems: Vec<String> = plan::BINARIES
        .iter()
        .filter_map(|name| remove_file(&bin.join(name)).err())
        .collect();
    let _ = std::fs::remove_dir(&bin);
    problems.extend(remove_from_path(&bin).err());
    problems
}

/// The bin folder of an install recorded somewhere other than this one.
fn other_bin(layout: &Layout) -> Option<PathBuf> {
    let (recorded, _) = win::read_text(plan::STATE_KEY, "InstallRoot").ok()??;
    plan::other_bin(Some(&recorded), layout)
}

/// The last window of an install. The keys are those of the default hotkey file.
const RUNNING: &str = "It starts with Windows from now on. With the default keys, alt + h, j, k and l move the focus from window to window, and alt + shift + e stops Mochi and brings every window back on screen. `mochic hotkeys` in a new terminal lists your keys.";

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::os::windows::fs::OpenOptionsExt;

    const NEW: Payload = Payload {
        mochi: b"new mochi",
        mochic: b"new mochic",
    };

    #[test]
    fn the_last_window_names_keys_the_default_file_binds() {
        let file = include_str!("../../mochi-hotkey/src/default.rs");
        let binds = |key: &str, command: &str| {
            file.lines().any(|line| {
                line.split_once(" : ")
                    .is_some_and(|(k, c)| k.trim() == key && c.trim() == command)
            })
        };
        for (key, command) in [
            ("alt + h", "focus left"),
            ("alt + j", "focus down"),
            ("alt + k", "focus up"),
            ("alt + l", "focus right"),
            ("alt + shift + e", "stop"),
        ] {
            assert!(binds(key, command), "{key} is not bound to {command}");
        }
        assert!(RUNNING.contains("alt + h, j, k and l"));
        assert!(RUNNING.contains("alt + shift + e"));
    }

    /// A folder of its own under TEMP, removed again even when a test fails.
    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("mochi-setup-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn old_pair(bin: &Path) {
        std::fs::write(bin.join("mochi.exe"), b"old mochi").unwrap();
        std::fs::write(bin.join("mochic.exe"), b"old mochic").unwrap();
    }

    /// Opens a file the way a program that shares nothing does, so it can be
    /// neither renamed nor replaced while the handle lives.
    fn hold(path: &Path) -> File {
        OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(path)
            .unwrap()
    }

    fn contents(bin: &Path) -> Vec<(String, String)> {
        let mut files: Vec<_> = std::fs::read_dir(bin)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let name = entry.file_name().to_string_lossy().into_owned();
                (name, std::fs::read_to_string(entry.path()).unwrap())
            })
            .collect();
        files.sort();
        files
    }

    fn pair(mochi: &str, mochic: &str) -> Vec<(String, String)> {
        vec![
            ("mochi.exe".into(), mochi.into()),
            ("mochic.exe".into(), mochic.into()),
        ]
    }

    #[test]
    fn both_files_are_replaced_and_nothing_else_is_left() {
        let dir = scratch("replace");
        old_pair(&dir.0);
        put_binaries(&dir.0, &NEW).unwrap();
        assert_eq!(contents(&dir.0), pair("new mochi", "new mochic"));
    }

    #[test]
    fn a_first_install_puts_both_files() {
        let dir = scratch("first");
        let bin = dir.0.join("bin");
        put_binaries(&bin, &NEW).unwrap();
        assert_eq!(contents(&bin), pair("new mochi", "new mochic"));
    }

    #[test]
    fn files_an_earlier_setup_left_behind_are_cleared() {
        let dir = scratch("leftover");
        old_pair(&dir.0);
        std::fs::write(dir.0.join("mochi.exe.old"), b"older mochi").unwrap();
        std::fs::write(dir.0.join("mochic.exe.new"), b"half a mochic").unwrap();
        put_binaries(&dir.0, &NEW).unwrap();
        assert_eq!(contents(&dir.0), pair("new mochi", "new mochic"));
    }

    #[test]
    fn a_held_mochi_leaves_both_old_files_in_place() {
        let dir = scratch("held-mochi");
        old_pair(&dir.0);
        let held = hold(&dir.0.join("mochi.exe"));
        assert!(put_binaries(&dir.0, &NEW).is_err());
        drop(held);
        assert_eq!(contents(&dir.0), pair("old mochi", "old mochic"));
    }

    #[test]
    fn a_held_mochic_leaves_both_old_files_in_place() {
        let dir = scratch("held-mochic");
        old_pair(&dir.0);
        let held = hold(&dir.0.join("mochic.exe"));
        assert!(put_binaries(&dir.0, &NEW).is_err());
        drop(held);
        assert_eq!(contents(&dir.0), pair("old mochi", "old mochic"));
    }

    #[test]
    fn a_leftover_that_cannot_go_leaves_both_old_files_in_place() {
        let dir = scratch("held-leftover");
        old_pair(&dir.0);
        std::fs::write(dir.0.join("mochic.exe.old"), b"older mochic").unwrap();
        let held = hold(&dir.0.join("mochic.exe.old"));
        assert!(put_binaries(&dir.0, &NEW).is_err());
        drop(held);
        std::fs::remove_file(dir.0.join("mochic.exe.old")).unwrap();
        assert_eq!(contents(&dir.0), pair("old mochi", "old mochic"));
    }

    #[test]
    fn a_lock_another_install_holds_reads_as_busy() {
        let dir = scratch("lock");
        assert!(
            matches!(hold_install_lock(&dir.0.join("bin")), Ok(None)),
            "a first install has no bin folder to lock yet"
        );

        let lock = dir.0.join(plan::INSTALL_LOCK);
        std::fs::write(&lock, b"").unwrap();
        let held = hold(&lock);
        assert!(
            matches!(hold_install_lock(&dir.0), Err(InstallBusy)),
            "a lock another install holds was taken for no lock at all"
        );
        drop(held);

        let ours = hold_install_lock(&dir.0);
        assert!(matches!(ours, Ok(Some(_))), "a free lock was not taken");
        drop(ours);
        assert!(!lock.exists(), "the last handle takes the file with it");
    }

    /// A failed step as the dialog shows it: what and where, then Windows' reason without its number.
    fn assert_plain(message: &str, start: &str) {
        assert!(message.starts_with(start), "{message}");
        let reason = &message[start.len()..];
        assert!(reason.starts_with(char::is_uppercase), "{message}");
        assert!(message.ends_with('.'), "{message}");
        assert!(!message.contains("os error"), "{message}");
    }

    #[test]
    fn a_bin_folder_that_cannot_be_made_reads_plainly() {
        let dir = scratch("words-create");
        std::fs::write(dir.0.join("file"), b"").unwrap();
        let bin = dir.0.join("file").join("bin");
        let message = put_binaries(&bin, &NEW).unwrap_err();
        assert_plain(&message, &format!("Could not create {}. ", bin.display()));
    }

    #[test]
    fn a_file_that_cannot_be_written_reads_plainly() {
        let dir = scratch("words-write");
        std::fs::write(dir.0.join("mochi.exe.new"), b"").unwrap();
        let held = hold(&dir.0.join("mochi.exe.new"));
        let message = put_binaries(&dir.0, &NEW).unwrap_err();
        drop(held);
        let path = dir.0.join("mochi.exe");
        assert_plain(&message, &format!("Could not write {}. ", path.display()));
    }

    #[test]
    fn a_held_file_reads_plainly() {
        let dir = scratch("words-replace");
        old_pair(&dir.0);
        let held = hold(&dir.0.join("mochi.exe"));
        let message = put_binaries(&dir.0, &NEW).unwrap_err();
        drop(held);
        let path = dir.0.join("mochi.exe");
        assert_plain(&message, &format!("Could not replace {}. ", path.display()));
    }

    #[test]
    fn an_uninstaller_that_cannot_be_copied_reads_plainly() {
        let dir = scratch("words-copy");
        let current = dir.0.join("Mochi-Setup.exe");
        std::fs::write(&current, b"setup").unwrap();
        let layout = Layout::new(&dir.0.join("missing"), &dir.0, &dir.0);
        let message = keep_setup_copy(&layout, Some(&current)).unwrap_err();
        let start = format!(
            "Could not copy the uninstaller to {}. ",
            layout.setup_copy.display()
        );
        assert_plain(&message, &start);
    }

    #[test]
    fn default_settings_that_cannot_be_written_read_plainly() {
        let dir = scratch("words-quickstart");
        let layout = Layout::new(&dir.0.join("missing"), &dir.0, &dir.0.join("profile"));
        let message = quickstart(&layout).unwrap_err();
        assert_plain(&message, "Could not write the default settings. ");
    }

    #[test]
    fn a_file_that_cannot_be_removed_reads_plainly() {
        let dir = scratch("words-remove");
        let path = dir.0.join("mochi.lnk");
        std::fs::write(&path, b"").unwrap();
        let held = hold(&path);
        let message = remove_file(&path).unwrap_err();
        drop(held);
        assert_plain(&message, &format!("Could not remove {}. ", path.display()));
    }

    #[test]
    fn the_download_address_is_the_page_the_readme_links() {
        let readme = include_str!("../../../README.md");
        assert!(readme.contains(&format!("[Download Mochi]({DOWNLOAD})")));
    }
}
