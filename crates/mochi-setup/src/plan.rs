//! What the setup decides, apart from the calls that carry it out, so the
//! tests can check every decision without touching the machine they run on.
//!
//! The rules match scripts\install.ps1 on purpose: an install made by either
//! one is upgraded or removed cleanly by the other.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub const RUN_VALUE: &str = "Mochi";
pub const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Mochi";
pub const STATE_KEY: &str = r"Software\Mochi";
pub const ENV_KEY: &str = "Environment";
pub const WATCHDOG_TASK: &str = "MochiWatchdog";
pub const SETUP_NAME: &str = "Mochi-Setup.exe";
pub const BINARIES: [&str; 2] = ["mochi.exe", "mochic.exe"];
/// Held open in the bin folder while the binaries are stopped and replaced;
/// `mochic start` refuses to start Mochi while it is held, so no watchdog can
/// bring back the Mochi being replaced. mochic reads the same name.
pub const INSTALL_LOCK: &str = "install.lock";

/// Every place the setup reads or writes, worked out from the folders
/// Windows names for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub root: PathBuf,
    pub bin: PathBuf,
    pub setup_copy: PathBuf,
    pub shortcut: PathBuf,
    pub stop_shortcut: PathBuf,
    pub config: PathBuf,
    pub hotkeys: PathBuf,
    pub legacy_hotkeys: PathBuf,
    /// The folder Mochi writes its log to.
    pub log_dir: PathBuf,
}

impl Layout {
    pub fn new(local_app_data: &Path, start_menu_programs: &Path, profile: &Path) -> Self {
        let root = local_app_data.join("Programs").join("Mochi");
        let hotkey_dir = profile.join(".config").join("mochi");
        Self {
            bin: root.join("bin"),
            setup_copy: root.join(SETUP_NAME),
            shortcut: start_menu_programs.join("Mochi.lnk"),
            stop_shortcut: start_menu_programs.join("Stop Mochi.lnk"),
            config: profile.join("mochi.json"),
            hotkeys: hotkey_dir.join("hotkeys"),
            legacy_hotkeys: hotkey_dir.join("whkdrc"),
            log_dir: local_app_data.join("mochi"),
            root,
        }
    }

    pub fn mochi(&self) -> PathBuf {
        self.bin.join("mochi.exe")
    }

    pub fn mochic(&self) -> PathBuf {
        self.bin.join("mochic.exe")
    }

    /// The Start menu entries: one starts Mochi, one stops it.
    pub fn shortcuts(&self) -> [Shortcut; 2] {
        let entry = |path: &Path, command: &str, description| Shortcut {
            path: path.to_path_buf(),
            arguments: format!("--headless \"{}\" {command}", self.mochic().display()),
            description,
        };
        [
            entry(&self.shortcut, "start", "Start Mochi"),
            entry(&self.stop_shortcut, "stop", "Stop Mochi"),
        ]
    }
}

/// A Start menu entry that runs one mochic command through a console nobody sees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shortcut {
    pub path: PathBuf,
    /// What conhost.exe is given.
    pub arguments: String,
    pub description: &'static str,
}

/// A step the setup hands to mochic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MochicStep {
    Quickstart,
    Start,
}

/// The dialog line for a mochic step that failed, from everything mochic
/// printed while it ran.
pub fn mochic_failed(step: MochicStep, said: &str, log_dir: &Path) -> String {
    let reason = mochic_reason(said);
    match step {
        MochicStep::Quickstart if reason.is_empty() => {
            "Could not write the default settings.".to_owned()
        }
        MochicStep::Quickstart => format!("Could not write the default settings. {reason}"),
        // mochi itself knows why it did not come up, and says so in its log.
        MochicStep::Start if reason.is_empty() || reason.contains(r"\\.\pipe\") => format!(
            "Could not start Mochi. The log in {} says why.",
            log_dir.display()
        ),
        MochicStep::Start => format!("Could not start Mochi. {reason}"),
    }
}

/// What `mochic start` warned about although Mochi came up: a settings file
/// it could not read, and that Mochi runs without it.
pub fn start_warning(said: &str) -> Option<String> {
    let at = said
        .lines()
        .position(|line| line.trim().starts_with("warning: "))?;
    let lines: Vec<&str> = said.lines().skip(at).map(str::trim).collect();
    Some(
        lines
            .join("\n")
            .replacen("warning: ", "", 1)
            .replace('`', ""),
    )
}

/// mochic's error line as sentences: the first line it starts with "mochic: ",
/// without error codes, one sentence per link of the cause chain.
fn mochic_reason(said: &str) -> String {
    let Some(line) = said.lines().find_map(|l| l.trim().strip_prefix("mochic: ")) else {
        return String::new();
    };
    without_error_codes(line)
        .split(": ")
        .filter_map(sentence)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The line without the codes Rust and Windows put after a reason: " (os error 5)", " (0x80070005)".
fn without_error_codes(line: &str) -> String {
    let mut rest = line;
    let mut out = String::new();
    while let Some(start) = rest.find(" (") {
        let inside = &rest[start + 2..];
        match inside.find(')') {
            Some(end) if is_error_code(&inside[..end]) => {
                out.push_str(&rest[..start]);
                rest = &inside[end + 1..];
            }
            _ => {
                out.push_str(&rest[..start + 2]);
                rest = inside;
            }
        }
    }
    out.push_str(rest);
    out
}

fn is_error_code(code: &str) -> bool {
    if let Some(number) = code.strip_prefix("os error ") {
        return number.trim_start_matches('-').parse::<u32>().is_ok();
    }
    code.strip_prefix("0x")
        .is_some_and(|hex| hex.len() == 8 && hex.chars().all(|c| c.is_ascii_hexdigit()))
}

fn sentence(part: &str) -> Option<String> {
    let part = part.trim().trim_end_matches('.').trim_end();
    let mut chars = part.chars();
    let first = chars.next()?;
    Some(format!("{}{}.", first.to_uppercase(), chars.as_str()))
}

#[cfg(test)]
mod mochic_words {
    use super::*;

    const LOG: &str = r"C:\Users\a\data\mochi";

    // mochic's own advice line; the real one names a folder through an unexpanded variable.
    const ADVICE: &str =
        "Run `mochic check` to test your configuration, or read the log in %DATA%\\mochi";

    fn exited() -> String {
        format!("mochic: mochi exited with code 1 without opening \\\\.\\pipe\\mochi.\n{ADVICE}")
    }

    fn no_pipe() -> String {
        format!(
            "mochic: mochi is running but did not open \\\\.\\pipe\\mochi within 10 seconds.\n{ADVICE}"
        )
    }

    const DENIED: &str = "wrote C:\\Users\\a\\mochi.json\nmochic: could not write C:\\Users\\a\\.config\\mochi\\hotkeys: Access is denied. (os error 5)";

    // The administrator start fails through Windows' own error, which ends in its code.
    const NOT_ELEVATED: &str = "mochic: could not start C:\\Users\\a\\Programs\\Mochi\\bin\\mochi.exe as administrator: Access is denied. (0x80070005)";

    fn assert_plain(message: &str) {
        assert!(!message.is_empty());
        assert!(!message.contains('\n'), "{message}");
        for term in ["mochic", "%", "os error", "0x", "pipe", "(1)", "`"] {
            assert!(!message.contains(term), "{term} in {message}");
        }
        assert!(message.starts_with("Could not "), "{message}");
        assert!(message.ends_with('.'), "{message}");
    }

    #[test]
    fn a_mochi_that_does_not_come_up_points_at_its_log() {
        for said in [exited(), no_pipe(), String::new()] {
            let message = mochic_failed(MochicStep::Start, &said, Path::new(LOG));
            assert_plain(&message);
            assert_eq!(
                message,
                "Could not start Mochi. The log in C:\\Users\\a\\data\\mochi says why."
            );
        }
    }

    #[test]
    fn default_settings_that_cannot_be_written_keep_the_reason_mochic_gave() {
        let message = mochic_failed(MochicStep::Quickstart, DENIED, Path::new(LOG));
        assert_plain(&message);
        assert_eq!(
            message,
            "Could not write the default settings. Could not write C:\\Users\\a\\.config\\mochi\\hotkeys. Access is denied."
        );
    }

    #[test]
    fn an_administrator_start_that_fails_keeps_its_reason_without_the_windows_code() {
        let message = mochic_failed(MochicStep::Start, NOT_ELEVATED, Path::new(LOG));
        assert_plain(&message);
        assert_eq!(
            message,
            "Could not start Mochi. Could not start C:\\Users\\a\\Programs\\Mochi\\bin\\mochi.exe as administrator. Access is denied."
        );
    }

    #[test]
    fn brackets_that_are_not_codes_stay_in_the_reason() {
        let said = "mochic: could not write C:\\Program Files (x86)\\m\\hotkeys: Access is denied. (os error 5)";
        let message = mochic_failed(MochicStep::Quickstart, said, Path::new(LOG));
        assert_plain(&message);
        assert_eq!(
            message,
            "Could not write the default settings. Could not write C:\\Program Files (x86)\\m\\hotkeys. Access is denied."
        );
    }

    #[test]
    fn a_quickstart_that_says_nothing_still_reads_as_a_sentence() {
        let message = mochic_failed(MochicStep::Quickstart, "", Path::new(LOG));
        assert_plain(&message);
        assert_eq!(message, "Could not write the default settings.");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Install,
    Uninstall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    pub mode: Mode,
    pub quiet: bool,
}

pub const USAGE: &str = "Mochi-Setup.exe [--uninstall] [--quiet]";

/// The arguments after the program name. Slashes are accepted too, as
/// Windows tools usually do.
pub fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Options, String> {
    let mut options = Options {
        mode: Mode::Install,
        quiet: false,
    };
    for arg in args {
        let text = arg.to_string_lossy().to_ascii_lowercase();
        match text.trim_start_matches(['-', '/']) {
            "uninstall" | "u" => options.mode = Mode::Uninstall,
            "quiet" | "q" | "s" | "silent" => options.quiet = true,
            _ => {
                return Err(format!(
                    "Unknown option: {}\n\nUse: {USAGE}",
                    arg.to_string_lossy()
                ));
            }
        }
    }
    Ok(options)
}

/// Whether the arguments ask for no dialogs, even when one of them is
/// unknown: a scripted install must not stop at a dialog nobody sees.
pub fn asks_for_quiet(args: impl IntoIterator<Item = OsString>) -> bool {
    args.into_iter().any(|arg| {
        let text = arg.to_string_lossy().to_ascii_lowercase();
        matches!(
            text.trim_start_matches(['-', '/']),
            "quiet" | "q" | "s" | "silent"
        )
    })
}

/// The bin folder of an install scripts\install.ps1 recorded in a folder
/// other than this one, or None when the record names this one or nothing.
/// A relative record is ignored: it would resolve against whatever folder
/// this setup happened to start in.
pub fn other_bin(recorded: Option<&str>, layout: &Layout) -> Option<PathBuf> {
    let root = PathBuf::from(recorded.map(str::trim).filter(|text| !text.is_empty())?);
    (root.is_absolute() && !same_path(&root, &layout.root)).then(|| root.join("bin"))
}

/// Expands %NAME% the way Windows does for a REG_EXPAND_SZ value: a name
/// with no variable behind it stays as it was written.
pub fn expand_vars(text: &str, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let value = after
            .find('%')
            .filter(|&end| end > 0)
            .and_then(|end| lookup(&after[..end]).map(|value| (end, value)));
        match value {
            Some((end, value)) => {
                out.push_str(&value);
                rest = &after[end + 1..];
            }
            None => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// The form a PATH entry is compared in: trimmed, unquoted, variables
/// expanded, no trailing backslash, case folded. The raw text is what gets
/// written back; this is only for deciding whether an entry is ours.
pub fn comparable(entry: &str, expand: &dyn Fn(&str) -> String) -> String {
    let text = entry.trim().trim_matches('"');
    if text.is_empty() {
        return String::new();
    }
    expand(text).trim_end_matches('\\').to_lowercase()
}

/// The user PATH with `dir` appended, or None when it is already on it.
///
/// Only the one entry is added and the rest of the value is left exactly as
/// it was, empty fields included: an empty field means the current
/// directory, and dropping it would change what the PATH does.
pub fn path_with(raw: &str, dir: &str, expand: &dyn Fn(&str) -> String) -> Option<String> {
    let wanted = comparable(dir, expand);
    if !raw.is_empty()
        && raw
            .split(';')
            .any(|entry| comparable(entry, expand) == wanted)
    {
        return None;
    }
    Some(if raw.is_empty() {
        dir.to_owned()
    } else if raw.ends_with(';') {
        format!("{raw}{dir}")
    } else {
        format!("{raw};{dir}")
    })
}

/// The user PATH without any entry that names `dir`, or None when there was
/// none to remove.
pub fn path_without(raw: &str, dir: &str, expand: &dyn Fn(&str) -> String) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let wanted = comparable(dir, expand);
    let entries: Vec<&str> = raw.split(';').collect();
    let kept: Vec<&str> = entries
        .iter()
        .copied()
        .filter(|entry| comparable(entry, expand) != wanted)
        .collect();
    (kept.len() != entries.len()).then(|| kept.join(";"))
}

/// Doubles every quote that ends a single quoted PowerShell string: `'` and U+2018 to U+201B.
fn single_quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        out.push(c);
        if matches!(c, '\'' | '\u{2018}'..='\u{201B}') {
            out.push(c);
        }
    }
    out
}

/// The Run value scripts\autostart.ps1 -Enable writes, word for word, so that
/// script reports it as registered and its -Disable removes it.
pub fn autostart_command(mochic: &Path) -> String {
    let quoted = single_quoted(&mochic.display().to_string());
    format!(
        "powershell.exe -NoProfile -WindowStyle Hidden -Command \"Start-Process -FilePath '{quoted}' -ArgumentList 'start' -WindowStyle Hidden\""
    )
}

/// Points the watchdog at this mochic, the way scripts\autostart.ps1 registers
/// it, and leaves the rest of the task as it is.
pub fn repoint_watchdog(mochic: &Path) -> String {
    let command = autostart_command(mochic);
    let (program, arguments) = command.split_once(' ').unwrap_or((&command, ""));
    format!(
        "Set-ScheduledTask -TaskName '{WATCHDOG_TASK}' -Action (New-ScheduledTaskAction -Execute '{program}' -Argument '{}') -ErrorAction Stop | Out-Null",
        single_quoted(arguments)
    )
}

/// Whether a Run value starts mochic, which is what makes it ours: the word
/// mochic on its own, with or without .exe.
pub fn runs_mochic(value: &str) -> bool {
    let lower = value.to_lowercase();
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    lower.match_indices("mochic").any(|(at, found)| {
        let before = lower[..at].chars().next_back();
        let after = lower[at + found.len()..].chars().next();
        !word(before) && !word(after)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunAction {
    Write,
    AlreadyThere,
    /// A value under the same name that does not run mochic belongs to
    /// another program and is not ours to replace.
    LeaveAlone,
}

pub fn run_action(current: Option<&str>, wanted: &str) -> RunAction {
    match current {
        None => RunAction::Write,
        Some(value) if value == wanted => RunAction::AlreadyThere,
        Some(value) if runs_mochic(value) => RunAction::Write,
        Some(_) => RunAction::LeaveAlone,
    }
}

/// What an uninstall does to the Run value, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStep {
    /// Delete mochic's value.
    Remove,
    /// Write the value scripts\autostart.ps1 -Enable saved over mochic's, then drop the saved copy.
    PutBack,
}

/// Mochic's value goes, and a saved one is written over it in one step, so no stop leaves the name free with the other program's value only in the backup.
pub fn run_removal(current: Option<&str>, saved: bool) -> &'static [RunStep] {
    match current {
        Some(value) if runs_mochic(value) && saved => &[RunStep::PutBack],
        Some(value) if runs_mochic(value) => &[RunStep::Remove],
        _ => &[],
    }
}

/// `mochic quickstart` writes whichever of the two files is missing and
/// never overwrites one, so it only has to run when one of them is.
pub fn needs_quickstart(config: bool, hotkeys: bool, legacy_hotkeys: bool) -> bool {
    !config || !(hotkeys || legacy_hotkeys)
}

/// Windows paths compare without regard to case or slash direction.
pub fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        p.display()
            .to_string()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    };
    norm(a) == norm(b)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegValue {
    Text(String),
    Number(u32),
}

/// The values of the Apps & features entry.
pub fn uninstall_entry(
    layout: &Layout,
    version: &str,
    size_bytes: u64,
) -> Vec<(&'static str, RegValue)> {
    let setup = layout.setup_copy.display();
    vec![
        ("DisplayName", RegValue::Text("Mochi".into())),
        ("Publisher", RegValue::Text("Mochi".into())),
        ("DisplayVersion", RegValue::Text(version.into())),
        (
            "DisplayIcon",
            RegValue::Text(format!("{},0", layout.mochi().display())),
        ),
        (
            "InstallLocation",
            RegValue::Text(layout.root.display().to_string()),
        ),
        (
            "UninstallString",
            RegValue::Text(format!("\"{setup}\" --uninstall")),
        ),
        (
            "QuietUninstallString",
            RegValue::Text(format!("\"{setup}\" --uninstall --quiet")),
        ),
        ("NoModify", RegValue::Number(1)),
        ("NoRepair", RegValue::Number(1)),
        (
            "EstimatedSize",
            RegValue::Number(u32::try_from(size_bytes.div_ceil(1024)).unwrap_or(u32::MAX)),
        ),
    ]
}

/// One window a Mochi that is gone had taken off screen or faded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub hwnd: isize,
    pub pid: u32,
    pub class: String,
    /// False for a window that was only faded and is still on screen.
    pub off_screen: bool,
}

/// What `off-screen.json` says, the record Mochi keeps of such windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    /// There is a file, and it is not a record.
    Damaged,
    Entries(Vec<Recorded>),
}

/// The record file, where recover.rs in crates/mochi puts it.
pub fn record_path(local_app_data: Option<&Path>, temp: &Path) -> PathBuf {
    local_app_data.map_or_else(
        || temp.join("mochi-off-screen.json"),
        |local| local.join("mochi").join("off-screen.json"),
    )
}

/// Reads the record. An entry that names no window is left out, as Mochi
/// leaves it out.
pub fn read_record(bytes: &[u8]) -> Record {
    let Ok(entries) = serde_json::from_slice::<Vec<serde_json::Value>>(bytes) else {
        return Record::Damaged;
    };
    let entry = |value: &serde_json::Value| {
        Some(Recorded {
            hwnd: isize::try_from(value.get("hwnd")?.as_i64()?).ok()?,
            pid: value
                .get("pid")
                .and_then(serde_json::Value::as_u64)
                .and_then(|pid| u32::try_from(pid).ok())
                .unwrap_or_default(),
            class: value
                .get("class")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            off_screen: value.get("behaviour").is_some_and(|how| !how.is_null()),
        })
    };
    Record::Entries(entries.iter().filter_map(entry).collect())
}

/// The class of a window that hosts an app of another process.
const FRAME_CLASS: &str = "ApplicationFrameWindow";

/// Whether the window that has the recorded number now is the recorded one:
/// Windows hands numbers out again.
///
/// The rule of recover.rs in crates/mochi. The record names the app inside a
/// frame window rather than the frame's own process, so there the class decides.
pub fn is_recorded(entry: &Recorded, pid: u32, class: &str) -> bool {
    let anonymous = entry.pid == 0 && entry.class.is_empty();
    anonymous || (entry.class == class && (entry.pid == pid || class == FRAME_CLASS))
}

/// Why nothing was changed while a program holds a `mochic mcp` open.
pub const MOCHIC_IN_USE: &str = "Another program is using Mochi's mochic (it runs mochic mcp). Close that program first, then try again. Nothing was changed.";

/// Whether one of these running mochics stays when the daemon stops.
///
/// `mochic mcp` runs for as long as the program that started it. Every other
/// one ends with the daemon, and one whose command line cannot be read, a
/// program of higher rights, is waited for like those.
pub fn holds_on(command_lines: &[Option<String>]) -> bool {
    command_lines
        .iter()
        .flatten()
        .any(|line| first_argument(line) == Some("mcp"))
}

/// The first word after the program in a command line.
fn first_argument(line: &str) -> Option<&str> {
    let line = line.trim_start();
    let rest = match line.strip_prefix('"') {
        Some(quoted) => quoted.split_once('"')?.1,
        None => line.split_once(char::is_whitespace)?.1,
    };
    rest.split_whitespace()
        .next()
        .map(|word| word.trim_matches('"'))
}

/// What has to happen before an uninstall touches anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GiveBack {
    /// Nothing waits, or a running Mochi gives its windows back when it stops.
    Nothing,
    /// Start Mochi, which brings the windows back, and stop it again.
    StartAndStop,
    /// Windows are hidden and there is no Mochi to bring them back.
    Refuse,
}

/// What the windows in the record look like right now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Owed {
    /// Windows that still exist, faded ones among them.
    pub living: usize,
    /// Those Mochi took off screen that are hidden at this moment.
    pub hidden: usize,
}

pub fn give_back(running: bool, installed: bool, record: &Record, owed: Owed) -> GiveBack {
    if running {
        return GiveBack::Nothing;
    }
    // A start moves a damaged file aside and still finds what it can. Without
    // a Mochi nobody can read it, and it must not keep Mochi here for good.
    if installed && (*record == Record::Damaged || owed.living > 0) {
        return GiveBack::StartAndStop;
    }
    if owed.hidden > 0 {
        return GiveBack::Refuse;
    }
    GiveBack::Nothing
}

/// What to do when the Mochi that was to give windows back did not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotStarted {
    /// No window is hidden, so a broken Mochi may go.
    GoOn,
    /// The record cannot be read, so nobody can say. Mochi may go all the same,
    /// or it could never be removed, and the closing words say so.
    GoOnUnsure,
    /// A window is hidden right now, and only a Mochi brings it back.
    Refuse,
}

pub fn not_started(record: &Record, owed: Owed) -> NotStarted {
    if owed.hidden > 0 {
        NotStarted::Refuse
    } else if *record == Record::Damaged {
        NotStarted::GoOnUnsure
    } else {
        NotStarted::GoOn
    }
}

/// The closing line when nobody can say whether a window is still hidden.
pub const MAYBE_HIDDEN: &str = "Mochi did not start and its list of hidden windows is damaged, so a window may still be hidden.";

/// Why nothing was removed.
pub const WINDOWS_STILL_HIDDEN: &str =
    "Some windows are still hidden, and starting Mochi brings them back.";

/// Why nothing was removed, when Mochi did not start to give windows back.
pub const MOCHI_DID_NOT_START: &str =
    "Mochi did not start, and it has to give windows back before it can be removed.";

/// The closing line for windows Mochi let go of without bringing them back.
/// None when there are none.
pub fn left_hidden(titles: &[String]) -> Option<String> {
    if titles.is_empty() {
        return None;
    }
    let names: Vec<&str> = titles
        .iter()
        .map(|title| match title.trim() {
            "" => "a window without a title",
            title => title,
        })
        .collect();
    Some(format!(
        "Still hidden, bring it back from the taskbar: {}.",
        names.join(", ")
    ))
}

/// The closing line after a start when the list was damaged: nobody can say whether Mochi found every window in it.
pub const UNREAD_HIDDEN: &str =
    "Mochi's list of hidden windows was damaged, so a window may still be hidden.";

/// The closing line after a Mochi that started gave windows back, from the record as it was before.
pub fn given_back(record: &Record, titles: &[String]) -> Option<String> {
    match record {
        Record::Damaged => Some(UNREAD_HIDDEN.to_owned()),
        Record::Entries(_) => left_hidden(titles),
    }
}

/// What an uninstall deletes, in order. Folders go only when they are empty
/// by then, so nothing the user put there is lost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removal {
    pub files: Vec<PathBuf>,
    pub dirs: Vec<PathBuf>,
    /// Set when the setup runs from the install folder: a running exe cannot
    /// delete itself, so this file and the folder go a moment after it exits.
    pub after_exit: Option<PathBuf>,
}

pub fn removal(layout: &Layout, current_exe: &Path) -> Removal {
    let mut files: Vec<PathBuf> = BINARIES.iter().map(|name| layout.bin.join(name)).collect();
    let running_copy = same_path(current_exe, &layout.setup_copy);
    let mut dirs = vec![layout.bin.clone()];
    if running_copy {
        return Removal {
            files,
            dirs,
            after_exit: Some(layout.setup_copy.clone()),
        };
    }
    files.push(layout.setup_copy.clone());
    dirs.push(layout.root.clone());
    Removal {
        files,
        dirs,
        after_exit: None,
    }
}

/// The arguments for a hidden cmd.exe that waits for this process to exit,
/// deletes `file` and then removes `dir` if it is empty. None for a path cmd
/// would read as something else; the file then stays behind, harmlessly.
pub fn cleanup_after_exit(file: &Path, dir: &Path) -> Option<String> {
    let file = file.display().to_string();
    let dir = dir.display().to_string();
    if [&file, &dir]
        .iter()
        .any(|p| p.contains(['"', '%']) || p.is_empty())
    {
        return None;
    }
    // ping is the one wait cmd offers that needs no console input.
    Some(format!(
        "/d /c ping -n 3 127.0.0.1 >nul & del /f /q \"{file}\" & rmdir \"{dir}\""
    ))
}

/// Why a step failed, in the words Windows has for it, without the error number Rust adds after them.
pub fn io_reason(e: &std::io::Error) -> String {
    let said = e.to_string();
    match e.raw_os_error() {
        Some(code) => said
            .strip_suffix(&format!(" (os error {code})"))
            .unwrap_or(&said)
            .to_owned(),
        None => said,
    }
}

/// A failed step as one line of a dialog: what could not be done, then why, as a sentence of its own.
pub fn could_not(action: &str, reason: &str) -> String {
    let mut chars = reason.trim().chars();
    let Some(first) = chars.next() else {
        return format!("Could not {action}.");
    };
    let reason: String = first.to_uppercase().chain(chars).collect();
    let end = if reason.ends_with(['.', '!', '?']) {
        ""
    } else {
        "."
    };
    format!("Could not {action}. {reason}{end}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none(text: &str) -> String {
        text.to_owned()
    }

    fn local(text: &str) -> String {
        text.replace("%LOCALAPPDATA%", r"C:\Users\a\AppData\Local")
    }

    const BIN: &str = r"C:\Users\a\AppData\Local\Programs\Mochi\bin";

    fn layout() -> Layout {
        Layout::new(
            Path::new(r"C:\Users\a\AppData\Local"),
            Path::new(r"C:\Users\a\AppData\Roaming\Microsoft\Windows\Start Menu\Programs"),
            Path::new(r"C:\Users\a"),
        )
    }

    #[test]
    fn a_start_that_left_the_settings_out_is_told_and_a_clean_one_is_not() {
        let said = "mochi started\nwarning: C:\\Users\\a\\mochi.json: line 12, column 20: not a colour\nMochi started without the settings in that file; `mochic check` shows what is wrong.";
        assert_eq!(
            start_warning(said).as_deref(),
            Some(
                "C:\\Users\\a\\mochi.json: line 12, column 20: not a colour\nMochi started without the settings in that file; mochic check shows what is wrong."
            )
        );
        assert_eq!(start_warning("mochi started"), None);
        assert_eq!(start_warning(""), None);
    }

    #[test]
    fn the_start_menu_has_an_entry_that_starts_and_one_that_stops() {
        let l = layout();
        let shortcuts = l.shortcuts();
        assert_eq!(shortcuts.len(), 2);
        assert_eq!(shortcuts[0].path, l.shortcut);
        assert!(shortcuts[0].arguments.ends_with(" start"), "{shortcuts:?}");
        let stop = &shortcuts[1];
        assert_eq!(
            stop.path.file_name().and_then(|name| name.to_str()),
            Some("Stop Mochi.lnk")
        );
        assert_eq!(stop.path.parent(), l.shortcut.parent());
        assert!(stop.arguments.ends_with(" stop"), "{stop:?}");
        assert!(
            stop.arguments
                .contains(&format!("\"{}\"", l.mochic().display())),
            "{stop:?}"
        );
    }

    #[test]
    fn layout_matches_the_install_script() {
        let l = layout();
        assert_eq!(l.bin, Path::new(BIN));
        assert_eq!(l.mochic(), Path::new(BIN).join("mochic.exe"));
        assert_eq!(
            l.setup_copy,
            Path::new(r"C:\Users\a\AppData\Local\Programs\Mochi\Mochi-Setup.exe")
        );
        assert!(l.shortcut.ends_with(r"Start Menu\Programs\Mochi.lnk"));
        assert_eq!(l.config, Path::new(r"C:\Users\a\mochi.json"));
        assert_eq!(l.hotkeys, Path::new(r"C:\Users\a\.config\mochi\hotkeys"));
        assert_eq!(
            l.legacy_hotkeys,
            Path::new(r"C:\Users\a\.config\mochi\whkdrc")
        );
    }

    #[test]
    fn arguments() {
        let parse = |args: &[&str]| parse_args(args.iter().map(OsString::from));
        assert_eq!(
            parse(&[]),
            Ok(Options {
                mode: Mode::Install,
                quiet: false
            })
        );
        assert_eq!(
            parse(&["--uninstall", "--quiet"]),
            Ok(Options {
                mode: Mode::Uninstall,
                quiet: true
            })
        );
        assert_eq!(
            parse(&["/S"]),
            Ok(Options {
                mode: Mode::Install,
                quiet: true
            })
        );
        assert!(parse(&["--frobnicate"]).is_err());
    }

    #[test]
    fn quiet_is_seen_even_beside_a_typo() {
        let quiet = |args: &[&str]| asks_for_quiet(args.iter().map(OsString::from));
        assert!(quiet(&["--quiet", "--frobnicate"]));
        assert!(quiet(&["/S"]));
        assert!(!quiet(&["--frobnicate"]));
    }

    #[test]
    fn another_recorded_install_is_found_only_elsewhere() {
        let l = layout();
        assert_eq!(other_bin(None, &l), None);
        assert_eq!(other_bin(Some("  "), &l), None);
        let same = l.root.display().to_string().to_lowercase() + "\\";
        assert_eq!(other_bin(Some(&same), &l), None);
        assert_eq!(other_bin(Some("tools"), &l), None);
        assert_eq!(
            other_bin(Some(r"D:\Apps\Mochi"), &l),
            Some(PathBuf::from(r"D:\Apps\Mochi\bin"))
        );
    }

    #[test]
    fn variables_expand_and_unknown_ones_stay() {
        let lookup = |name: &str| (name == "HOME").then(|| r"C:\Users\a".to_owned());
        assert_eq!(expand_vars(r"%HOME%\bin", &lookup), r"C:\Users\a\bin");
        assert_eq!(
            expand_vars(r"%NOPE%\bin;%HOME%", &lookup),
            r"%NOPE%\bin;C:\Users\a"
        );
        assert_eq!(expand_vars("100%", &lookup), "100%");
        assert_eq!(expand_vars("%%HOME%", &lookup), r"%C:\Users\a");
    }

    #[test]
    fn path_is_added_to_an_empty_value() {
        assert_eq!(path_with("", BIN, &none).as_deref(), Some(BIN));
    }

    #[test]
    fn path_is_appended_and_the_rest_left_as_it_was() {
        let raw = r"%USERPROFILE%\bin;;C:\Tools";
        assert_eq!(path_with(raw, BIN, &none), Some(format!("{raw};{BIN}")));
        assert_eq!(
            path_with("C:\\Tools;", BIN, &none),
            Some(format!("C:\\Tools;{BIN}"))
        );
    }

    #[test]
    fn path_already_present_in_any_spelling_is_not_added_twice() {
        for spelling in [
            BIN.to_owned(),
            format!("{BIN}\\"),
            format!("\"{BIN}\""),
            BIN.to_uppercase(),
            r"%LOCALAPPDATA%\Programs\Mochi\bin".to_owned(),
        ] {
            let raw = format!(r"C:\Tools;{spelling}");
            assert_eq!(path_with(&raw, BIN, &local), None, "{spelling}");
        }
    }

    #[test]
    fn path_removal_takes_every_spelling_and_keeps_the_rest() {
        let raw = format!(r"C:\Tools;;%LOCALAPPDATA%\Programs\Mochi\bin;D:\x;{BIN}\");
        assert_eq!(
            path_without(&raw, BIN, &local).as_deref(),
            Some(r"C:\Tools;;D:\x")
        );
        assert_eq!(path_without(r"C:\Tools;D:\x", BIN, &local), None);
        assert_eq!(path_without("", BIN, &local), None);
        assert_eq!(path_without(BIN, BIN, &local).as_deref(), Some(""));
    }

    #[test]
    fn the_watchdog_is_pointed_at_this_install_as_the_script_registers_it() {
        let mochic = Path::new(r"C:\Users\o'neil\bin\mochic.exe");
        assert_eq!(
            repoint_watchdog(mochic),
            r#"Set-ScheduledTask -TaskName 'MochiWatchdog' -Action (New-ScheduledTaskAction -Execute 'powershell.exe' -Argument '-NoProfile -WindowStyle Hidden -Command "Start-Process -FilePath ''C:\Users\o''''neil\bin\mochic.exe'' -ArgumentList ''start'' -WindowStyle Hidden"') -ErrorAction Stop | Out-Null"#
        );
        let script = include_str!("../../../scripts/autostart.ps1");
        for part in [
            "$script:WatchdogTask = 'MochiWatchdog'",
            "New-ScheduledTaskAction -Execute 'powershell.exe'",
            r#"-Argument "-NoProfile -WindowStyle Hidden -Command `"$inner`"""#,
            r#"$inner = "Start-Process -FilePath '$quoted' -ArgumentList 'start' -WindowStyle Hidden""#,
        ] {
            assert!(script.contains(part), "autostart.ps1 lacks {part}");
        }
    }

    #[test]
    fn the_script_never_takes_the_mochi_of_somebody_else_for_its_own() {
        let script = include_str!("../../../scripts/install.ps1");
        assert!(script.contains("Get-OwnProcess -Name mochi"));
        assert!(!script.contains("Get-Process -Name mochi"));
    }

    #[test]
    fn the_script_names_the_folder_of_the_logs_not_a_file_that_never_exists() {
        let script = include_str!("../../../scripts/install.ps1");
        assert!(script.contains("$LogPath = Join-Path $env:LOCALAPPDATA 'mochi'"));
        assert!(!script.contains(r"mochi\mochi.log"));
        assert!(!script.contains("and read $LogPath"));
    }

    #[test]
    fn autostart_command_is_the_one_the_scripts_write() {
        let command = autostart_command(Path::new(r"C:\Users\o'neil\bin\mochic.exe"));
        assert_eq!(
            command,
            r#"powershell.exe -NoProfile -WindowStyle Hidden -Command "Start-Process -FilePath 'C:\Users\o''neil\bin\mochic.exe' -ArgumentList 'start' -WindowStyle Hidden""#
        );
        assert!(runs_mochic(&command));
    }

    #[test]
    fn typographic_apostrophes_in_the_path_are_doubled_like_a_plain_one() {
        for quote in ['\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}'] {
            let command = autostart_command(Path::new(&format!(r"C:\{quote}\mochic.exe")));
            assert!(
                command.contains(&format!(r"'C:\{quote}{quote}\mochic.exe'")),
                "{command}"
            );
        }
        let mochic = Path::new(r"C:\Users\Zoë’s PC\bin\mochic.exe");
        assert_eq!(
            autostart_command(mochic),
            r#"powershell.exe -NoProfile -WindowStyle Hidden -Command "Start-Process -FilePath 'C:\Users\Zoë’’s PC\bin\mochic.exe' -ArgumentList 'start' -WindowStyle Hidden""#
        );
        let watchdog = repoint_watchdog(mochic);
        assert!(watchdog.contains(r"-FilePath ''C:\Users\Zoë’’’’s PC\bin\mochic.exe''"));
        let escape = r#"-replace "(['\u2018-\u201B])", '$1$1'"#;
        for (name, script, uses) in [
            (
                "autostart.ps1",
                include_str!("../../../scripts/autostart.ps1"),
                2,
            ),
            (
                "install.ps1",
                include_str!("../../../scripts/install.ps1"),
                1,
            ),
        ] {
            assert_eq!(
                script.matches(escape).count(),
                uses,
                "{name} doubles only '"
            );
        }
    }

    #[test]
    fn only_a_word_mochic_counts_as_ours() {
        assert!(runs_mochic(r"C:\bin\MOCHIC.EXE start"));
        assert!(runs_mochic("mochic start"));
        assert!(!runs_mochic(r"C:\bin\mochicat.exe"));
        assert!(!runs_mochic(r"C:\bin\mochi.exe"));
        assert!(!runs_mochic("my_mochic"));
        assert!(!runs_mochic(""));
    }

    #[test]
    fn run_value_decisions() {
        let wanted = autostart_command(Path::new(r"C:\b\mochic.exe"));
        assert_eq!(run_action(None, &wanted), RunAction::Write);
        assert_eq!(run_action(Some(&wanted), &wanted), RunAction::AlreadyThere);
        assert_eq!(
            run_action(Some(r"D:\old\mochic.exe start"), &wanted),
            RunAction::Write
        );
        assert_eq!(
            run_action(Some(r"C:\Other\app.exe"), &wanted),
            RunAction::LeaveAlone
        );
    }

    #[test]
    fn a_saved_run_value_replaces_ours_without_a_moment_in_between() {
        let ours = autostart_command(Path::new(r"C:\b\mochic.exe"));
        assert_eq!(
            run_removal(Some(&ours), true),
            &[RunStep::PutBack],
            "a stop after removing ours left the other program's value only in the backup"
        );
        assert_eq!(run_removal(Some(&ours), false), &[RunStep::Remove]);
        assert_eq!(run_removal(None, true), &[] as &[RunStep]);
        assert_eq!(
            run_removal(Some(r"C:\Other\app.exe"), true),
            &[] as &[RunStep]
        );
    }

    #[test]
    fn quickstart_runs_only_when_a_file_is_missing() {
        assert!(!needs_quickstart(true, true, false));
        assert!(!needs_quickstart(true, false, true));
        assert!(needs_quickstart(false, true, false));
        assert!(needs_quickstart(true, false, false));
    }

    #[test]
    fn paths_compare_like_windows_does() {
        assert!(same_path(Path::new(r"C:\A\b.exe"), Path::new("c:/a/B.EXE")));
        assert!(!same_path(
            Path::new(r"C:\A\b.exe"),
            Path::new(r"C:\A\c.exe")
        ));
    }

    #[test]
    fn uninstall_entry_points_at_the_copy_in_the_install_folder() {
        let entry = uninstall_entry(&layout(), "0.1.21", 5_000_000);
        let get = |name: &str| {
            entry
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(get("DisplayName"), Some(RegValue::Text("Mochi".into())));
        assert_eq!(get("Publisher"), Some(RegValue::Text("Mochi".into())));
        assert_eq!(get("DisplayVersion"), Some(RegValue::Text("0.1.21".into())));
        assert_eq!(
            get("UninstallString"),
            Some(RegValue::Text(
                r#""C:\Users\a\AppData\Local\Programs\Mochi\Mochi-Setup.exe" --uninstall"#.into()
            ))
        );
        assert_eq!(get("NoModify"), Some(RegValue::Number(1)));
        assert_eq!(get("NoRepair"), Some(RegValue::Number(1)));
        assert_eq!(get("EstimatedSize"), Some(RegValue::Number(4883)));
    }

    fn recorded(hwnd: isize, off_screen: bool) -> Recorded {
        Recorded {
            hwnd,
            pid: 42,
            class: "Editor".into(),
            off_screen,
        }
    }

    #[test]
    fn hidden_windows_decide_what_comes_before_an_uninstall() {
        use GiveBack::{Nothing, Refuse, StartAndStop};
        let entries = Record::Entries(Vec::new());
        let owed = |living, hidden| Owed { living, hidden };
        for (case, running, installed, record, owed, expected) in [
            ("no record", false, true, &entries, owed(0, 0), Nothing),
            (
                "damaged",
                false,
                true,
                &Record::Damaged,
                owed(0, 0),
                StartAndStop,
            ),
            (
                "damaged, no Mochi",
                false,
                false,
                &Record::Damaged,
                owed(0, 0),
                Nothing,
            ),
            (
                "a hidden window",
                false,
                true,
                &entries,
                owed(1, 1),
                StartAndStop,
            ),
            (
                "a faded window",
                false,
                true,
                &entries,
                owed(1, 0),
                StartAndStop,
            ),
            ("Mochi runs", true, true, &entries, owed(1, 1), Nothing),
            (
                "hidden, no Mochi",
                false,
                false,
                &entries,
                owed(1, 1),
                Refuse,
            ),
            (
                "back already, no Mochi",
                false,
                false,
                &entries,
                owed(1, 0),
                Nothing,
            ),
        ] {
            assert_eq!(
                give_back(running, installed, record, owed),
                expected,
                "{case}"
            );
        }
    }

    #[test]
    fn a_mochi_that_does_not_start_is_kept_only_for_a_hidden_window() {
        let entries = Record::Entries(vec![recorded(1, true)]);
        let owed = |living, hidden| Owed { living, hidden };
        assert_eq!(not_started(&entries, owed(1, 1)), NotStarted::Refuse);
        assert_eq!(not_started(&entries, owed(1, 0)), NotStarted::GoOn);
        assert_eq!(
            not_started(&Record::Damaged, owed(0, 0)),
            NotStarted::GoOnUnsure
        );
    }

    #[test]
    fn only_an_mcp_server_outlives_the_daemon() {
        for (line, expected) in [
            (Some(r#""C:\Users\a b\Mochi\bin\mochic.exe" mcp"#), true),
            (Some(r"C:\Mochi\mochic.exe mcp"), true),
            (Some(r#"mochic  "mcp" "#), true),
            (Some(r#""C:\Mochi\mochic.exe" subscribe bar"#), false),
            (Some(r"mochic start"), false),
            (Some(r"mochic subscribe mcp"), false),
            (Some(r#""C:\tools\mcp mcp\mochic.exe" start"#), false),
            (Some(r#""C:\my mcp tools\mochic.exe" start"#), false),
            (Some(r"C:\Mochi\mochic.exe"), false),
            (Some(""), false),
            (None, false),
        ] {
            let lines = [Some("mochic start".to_owned()), line.map(str::to_owned)];
            assert_eq!(holds_on(&lines), expected, "{line:?}");
        }
        assert!(!holds_on(&[]));
    }

    #[test]
    fn the_record_is_read_the_way_mochi_writes_it() {
        let text = br#"[
            { "hwnd": 1, "pid": 42, "class": "Editor", "behaviour": "Cloak", "faded": false },
            { "hwnd": 2, "pid": 42, "class": "Editor", "behaviour": null, "faded": true },
            { "hwnd": 3 },
            { "pid": 7 }
        ]"#;
        let anonymous = Recorded {
            hwnd: 3,
            pid: 0,
            class: String::new(),
            off_screen: false,
        };
        assert_eq!(
            read_record(text),
            Record::Entries(vec![
                recorded(1, true),
                recorded(2, false),
                anonymous.clone()
            ])
        );
        assert_eq!(read_record(b"[]"), Record::Entries(Vec::new()));
        for damaged in [&b""[..], b"\0\0\0", b"{}", b"[{"] {
            assert_eq!(read_record(damaged), Record::Damaged);
        }

        let entry = recorded(1, true);
        assert!(is_recorded(&entry, 42, "Editor"));
        assert!(!is_recorded(&entry, 43, "Editor"), "the number was reused");
        assert!(!is_recorded(&entry, 42, "Tooltip"));
        assert!(is_recorded(&anonymous, 9, "Anything"));
        let app = Recorded {
            class: FRAME_CLASS.into(),
            ..entry
        };
        assert!(is_recorded(&app, 9, FRAME_CLASS), "the host's own process");
    }

    #[test]
    fn the_record_is_looked_for_where_mochi_puts_it() {
        let temp = Path::new("temp");
        assert_eq!(
            record_path(Some(Path::new("local")), temp),
            Path::new("local").join("mochi").join("off-screen.json")
        );
        assert_eq!(record_path(None, temp), temp.join("mochi-off-screen.json"));
    }

    #[test]
    fn a_window_that_stays_hidden_is_named() {
        assert_eq!(left_hidden(&[]), None);
        assert_eq!(
            left_hidden(&["Notes".into(), " ".into()]).as_deref(),
            Some("Still hidden, bring it back from the taskbar: Notes, a window without a title.")
        );
    }

    #[test]
    fn a_damaged_record_is_told_also_when_mochi_started() {
        assert_eq!(
            given_back(&Record::Damaged, &[]).as_deref(),
            Some(UNREAD_HIDDEN),
            "a damaged record may name windows that are still hidden"
        );
        let entries = Record::Entries(vec![recorded(1, true)]);
        assert_eq!(given_back(&entries, &[]), None);
        assert_eq!(
            given_back(&entries, &["Notes".into()]),
            left_hidden(&["Notes".into()])
        );
    }

    #[test]
    fn uninstall_from_a_download_removes_everything_now() {
        let l = layout();
        let plan = removal(&l, Path::new(r"C:\Users\a\Downloads\Mochi-Setup.exe"));
        assert_eq!(
            plan.files,
            vec![l.mochi(), l.mochic(), l.setup_copy.clone()]
        );
        assert_eq!(plan.dirs, vec![l.bin.clone(), l.root.clone()]);
        assert_eq!(plan.after_exit, None);
    }

    #[test]
    fn uninstall_from_the_installed_copy_leaves_itself_for_after_exit() {
        let l = layout();
        let running = PathBuf::from(l.setup_copy.display().to_string().to_uppercase());
        let plan = removal(&l, &running);
        assert_eq!(plan.files, vec![l.mochi(), l.mochic()]);
        assert_eq!(plan.dirs, vec![l.bin.clone()]);
        assert_eq!(plan.after_exit, Some(l.setup_copy.clone()));
    }

    #[test]
    fn cleanup_command_quotes_paths_and_refuses_what_cmd_would_rewrite() {
        let l = layout();
        let args = cleanup_after_exit(&l.setup_copy, &l.root).unwrap();
        assert!(
            args.contains(r#"del /f /q "C:\Users\a\AppData\Local\Programs\Mochi\Mochi-Setup.exe""#)
        );
        assert!(args.ends_with(r#"rmdir "C:\Users\a\AppData\Local\Programs\Mochi""#));
        assert!(
            !args.contains("/s"),
            "the folder must only go when it is empty"
        );
        assert_eq!(
            cleanup_after_exit(Path::new(r"C:\100%\x.exe"), &l.root),
            None
        );
    }

    #[test]
    fn a_failed_step_keeps_the_words_of_windows_without_the_number() {
        let reason = io_reason(&std::io::Error::from_raw_os_error(5));
        assert!(!reason.is_empty());
        assert!(!reason.contains("os error"), "{reason}");
        let message = could_not(r"create C:\Mochi\bin", &reason);
        assert!(
            message.starts_with(r"Could not create C:\Mochi\bin. "),
            "{message}"
        );
        assert!(message.ends_with('.'), "{message}");
        let other = io_reason(&std::io::Error::other("the share is offline"));
        assert_eq!(
            could_not("start Mochi", &other),
            "Could not start Mochi. The share is offline."
        );
        assert_eq!(could_not("start Mochi", " "), "Could not start Mochi.");
    }
}
