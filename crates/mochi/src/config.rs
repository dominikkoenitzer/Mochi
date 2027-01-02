//! Where the configuration lives, how it is read and how Mochi notices that it
//! changed.
//!
//! The schema itself belongs to `mochi-core`: this module resolves the path,
//! reads the two files ([`Loaded`]), writes the quickstart stub and watches for
//! changes. Applying a [`mochi_core::config::Config`] to the model is
//! [`crate::wm::WindowManager::reload_config`]'s job.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use mochi_core::config::Config;
use mochi_core::rules::{RuleSets, load_app_specific_configuration};
use notify::event::ModifyKind;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::events::{Event, EventSender};
use crate::folder_watch::{Aim, Watches, leads_to};

/// File name Mochi looks for in the user profile.
pub const CONFIG_FILE_NAME: &str = "mochi.json";

/// Environment variable that overrides the configuration path.
pub const CONFIG_ENV: &str = "MOCHI_CONFIG";

/// Environment variable that overrides the hotkey file path.
pub const HOTKEYS_ENV: &str = "MOCHI_HOTKEYS";

/// Where the hotkey file lives when nothing says otherwise, relative to the
/// user profile.
pub const HOTKEYS_PATH: [&str; 3] = [".config", "mochi", "hotkeys"];

/// The other file name [`resolve_hotkeys_path`] accepts, for a setup that
/// arrived from a standalone hotkey daemon and still uses its file name.
pub const HOTKEYS_LEGACY_FILE_NAME: &str = "whkdrc";

/// Editors save by writing a temporary file and renaming it, which produces a
/// burst of events. The watcher waits for this long of quiet before it reports
/// one change, so a burst costs one reload and the last write in it still wins.
const DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(250);

/// The stub the `quickstart` command writes, the same one `mochic quickstart` writes.
pub const DEFAULT_CONFIG: &str = mochi_core::config::QUICKSTART;

/// Resolves the configuration path.
///
/// Precedence: the `--config` argument, then `MOCHI_CONFIG`, then
/// `%USERPROFILE%\mochi.json`.
pub fn resolve_path(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    if let Some(from_env) = std::env::var_os(CONFIG_ENV).filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(from_env));
    }
    Ok(user_profile()?.join(CONFIG_FILE_NAME))
}

/// Both names the hotkey file is accepted under, in the directory it lives in.
///
/// Empty when the path was given explicitly: a `--hotkeys` argument names one
/// file and nothing else counts.
pub fn hotkey_candidates(explicit: Option<&Path>) -> Result<Vec<PathBuf>> {
    if explicit.is_some() || std::env::var_os(HOTKEYS_ENV).is_some_and(|v| !v.is_empty()) {
        return Ok(Vec::new());
    }
    let directory = HOTKEYS_PATH
        .iter()
        .take(HOTKEYS_PATH.len() - 1)
        .fold(user_profile()?, |path, part| path.join(part));
    Ok(vec![
        directory.join(HOTKEYS_PATH[HOTKEYS_PATH.len() - 1]),
        directory.join(HOTKEYS_LEGACY_FILE_NAME),
    ])
}

/// Resolves the hotkey file path.
///
/// Precedence: the `--hotkeys` argument, then `MOCHI_HOTKEYS`, then
/// `%USERPROFILE%\.config\mochi\hotkeys`, then the same directory's `whkdrc`.
/// The last one is there so a desktop that came from a standalone hotkey daemon
/// keeps working the day Mochi takes the job over: the file is read where it
/// already lies, under the name it already has.
///
/// When neither file exists the first path is returned anyway, so the watcher
/// has something to wait on and the file starts working the moment it appears.
pub fn resolve_hotkeys_path(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    if let Some(from_env) = std::env::var_os(HOTKEYS_ENV).filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(from_env));
    }

    let directory = HOTKEYS_PATH
        .iter()
        .take(HOTKEYS_PATH.len() - 1)
        .fold(user_profile()?, |path, part| path.join(part));
    let preferred = directory.join(HOTKEYS_PATH[HOTKEYS_PATH.len() - 1]);
    if preferred.exists() {
        return Ok(preferred);
    }

    let legacy = directory.join(HOTKEYS_LEGACY_FILE_NAME);
    if legacy.exists() {
        return Ok(legacy);
    }
    Ok(preferred)
}

/// Reads and parses the hotkey file.
///
/// A missing file is not an error and not a warning: hotkeys are optional, and
/// plenty of setups drive Mochi from a separate hotkey daemon or from scripts.
/// A missing or unreadable file still binds [`mochi_hotkey::WAY_OUT`], so the
/// keys that turn tiling off and stop Mochi always work. A setup that wants no
/// keys at all keeps an empty file, or starts the daemon with `--no-hotkeys`.
/// A file that is there but has broken lines is loaded anyway, with every bad
/// line reported: one typo must not cost the user all fifty of their working
/// bindings. The errors come back so the daemon can log them and `mochic
/// hotkeys` can show them.
pub fn load_hotkeys(path: &Path) -> (mochi_hotkey::Bindings, Vec<String>) {
    match try_load_hotkeys(path) {
        Ok(loaded) => loaded,
        Err(message) => (way_out(), vec![message]),
    }
}

/// [`load_hotkeys`], failing with the reason when the file is there and could not be read.
pub fn try_load_hotkeys(path: &Path) -> Result<(mochi_hotkey::Bindings, Vec<String>), String> {
    if !path.exists() {
        tracing::info!(
            path = %path.display(),
            "no hotkey file, Mochi binds only the keys that turn tiling off and stop it"
        );
        return Ok((way_out(), Vec::new()));
    }

    let text = match while_held(|| std::fs::read_to_string(path)) {
        Ok(text) => text,
        Err(e) => {
            let message = if e.kind() == std::io::ErrorKind::InvalidData {
                format!(
                    "{} is not UTF-8 text, so Mochi binds no keys from it: save it as UTF-8.",
                    path.display()
                )
            } else {
                format!("could not read {}: {e}", path.display())
            };
            tracing::error!(message);
            return Err(message);
        }
    };

    let (bindings, errors) = mochi_hotkey::Bindings::parse_lossy(&text);
    for error in &errors {
        tracing::error!(path = %path.display(), "{error}");
    }
    tracing::info!(
        path = %path.display(),
        bindings = bindings.len(),
        broken = errors.len(),
        "loaded the hotkeys"
    );
    Ok((
        bindings,
        errors
            .iter()
            .map(std::string::ToString::to_string)
            .collect(),
    ))
}

/// The bindings of [`mochi_hotkey::WAY_OUT`], which the tests hold to the grammar.
pub fn way_out() -> mochi_hotkey::Bindings {
    mochi_hotkey::Bindings::parse(mochi_hotkey::WAY_OUT).unwrap_or_default()
}

/// Runs `read` again for up to half a second while another program holds the file, as no later event reports it.
fn while_held(read: impl Fn() -> std::io::Result<String>) -> std::io::Result<String> {
    let until = std::time::Instant::now() + std::time::Duration::from_millis(500);
    loop {
        match read() {
            // ERROR_SHARING_VIOLATION and ERROR_LOCK_VIOLATION.
            Err(e)
                if matches!(e.raw_os_error(), Some(32 | 33))
                    && std::time::Instant::now() < until =>
            {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            result => return result,
        }
    }
}

/// The user profile directory, the home of `mochi.json`.
pub fn user_profile() -> Result<PathBuf> {
    std::env::var_os("USERPROFILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .context("USERPROFILE is not set, so the configuration path cannot be resolved")
}

/// Writes [`DEFAULT_CONFIG`] to `path` unless something is already there.
///
/// Returns true when a file was written.
pub fn write_default(path: &Path) -> Result<bool> {
    write_if_absent(path, DEFAULT_CONFIG)
}

/// Writes the shipped hotkey file to `path` unless something is already there.
///
/// Returns true when a file was written.
pub fn write_default_hotkeys(path: &Path) -> Result<bool> {
    write_if_absent(path, mochi_hotkey::DEFAULT)
}

/// Creates the parent directory and writes `contents`, never clobbering.
///
/// With the desktop user's rights when Mochi runs as administrator: the
/// file belongs in the user's profile, and to the user.
fn write_if_absent(path: &Path, contents: &str) -> Result<bool> {
    crate::platform::user::as_user(|| write_if_absent_as_is(path, contents))
}

fn write_if_absent_as_is(path: &Path, contents: &str) -> Result<bool> {
    if path.exists() {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    write_whole(path, |file| {
        use std::io::Write as _;
        file.write_all(contents.as_bytes())
    })
    .with_context(|| format!("could not write {}", path.display()))
}

/// Writes `path` through a temporary file next to it, so it is there whole or not at all.
///
/// Returns false when a file appeared at `path` meanwhile; that file is left alone.
fn write_whole(
    path: &Path,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<bool> {
    // A link to a file not made yet is written through, as a plain write did.
    let resolved = std::fs::read_link(path).map(|to| path.parent().unwrap_or(path).join(to));
    let path = resolved.as_deref().unwrap_or(path);
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{}.new", std::process::id()));
    let temporary = PathBuf::from(name);
    let written = std::fs::File::create(&temporary).and_then(|mut file| {
        write(&mut file)?;
        file.sync_all()
    });
    if let Err(e) = written {
        let _ = std::fs::remove_file(&temporary);
        return Err(e);
    }
    // A hard link fails on a file that is there, where a rename would replace it.
    let placed = match std::fs::hard_link(&temporary, path) {
        Ok(()) => Ok(true),
        Err(_) if path.symlink_metadata().is_ok() => Ok(false),
        // A volume without hard links gets a rename, once no file is there.
        Err(_) => std::fs::rename(&temporary, path).map(|()| true),
    };
    let _ = std::fs::remove_file(&temporary);
    placed
}

/// Everything one configuration load produced.
#[derive(Debug, Clone, Default)]
pub struct Loaded {
    /// The parsed `mochi.json`. [`Config::default`] when there is no file.
    pub config: Config,
    /// The rules from `app_specific_configuration_path`, empty when there is none.
    pub app_rules: RuleSets,
    /// The community rule file that was read, for the log and for `state`.
    pub app_path: Option<PathBuf>,
    /// Why the file `app_path` names gave no rules, when it could not be read or parsed.
    pub app_problem: Option<String>,
    /// Whether [`Loaded::keep_last_read`] put back the rules last read from that file.
    pub app_rules_kept: bool,
    /// `false` when no configuration file existed and the defaults were used.
    pub present: bool,
}

/// The application rules last read, and the file they came from.
#[derive(Debug, Clone)]
pub struct AppRules {
    /// The file, with its variables expanded.
    pub path: PathBuf,
    /// What was read from it.
    pub rules: RuleSets,
}

impl Loaded {
    /// Puts back the rules last read from this same file when it could not be read, and returns what to remember.
    pub fn keep_last_read(&mut self, last: Option<AppRules>) -> Option<AppRules> {
        let path = self.app_path.clone()?;
        if self.app_problem.is_none() {
            return Some(AppRules {
                path,
                rules: self.app_rules.clone(),
            });
        }
        let last = last.filter(|last| last.path == path)?;
        self.app_rules.clone_from(&last.rules);
        self.app_rules_kept = true;
        Some(last)
    }

    /// What is wrong with the rules file, without a full stop; `None` when it was read or none is named.
    #[must_use]
    pub fn app_problem_text(&self) -> Option<String> {
        let problem = self.app_problem.as_ref()?;
        let path = self.app_path.as_deref().unwrap_or(Path::new(""));
        let in_force = if self.app_rules_kept {
            "the rules last read from it stay in force"
        } else {
            "none of its rules are in force"
        };
        Some(format!(
            "the application rules file {} {problem}, so {in_force}",
            path.display()
        ))
    }
}

/// Reads `mochi.json` and, if it names one, the community rule file next to it.
///
/// A missing `mochi.json` is not an error: Mochi has working defaults, and
/// refusing to start because a file is absent would be the wrong trade for a
/// window manager. A file that *is* there but does not parse is an error, so a
/// typo is loud instead of silently reverting the desktop to the defaults.
///
/// # Errors
///
/// When the file exists and cannot be read or parsed. A broken community rule
/// file is not an error, because it is not Mochi's file: why is in [`Loaded::app_problem`].
pub fn load(path: &Path) -> Result<Loaded> {
    if !path.exists() {
        tracing::info!(path = %path.display(), "no configuration file, using the defaults");
        return Ok(Loaded::default());
    }

    let text = while_held(|| std::fs::read_to_string(path)).map_err(|e| {
        if e.kind() == std::io::ErrorKind::InvalidData {
            anyhow::anyhow!(
                "{} is not UTF-8 text, so Mochi cannot read it: save it as UTF-8.",
                path.display()
            )
        } else {
            anyhow::Error::new(e).context(format!("could not read {}", path.display()))
        }
    })?;
    let config =
        Config::from_json(&text).with_context(|| format!("could not parse {}", path.display()))?;

    let mut loaded = Loaded {
        app_rules: RuleSets::new(),
        app_path: None,
        app_problem: None,
        app_rules_kept: false,
        present: true,
        config,
    };

    if let Some(raw) = loaded.config.app_specific_configuration_path.clone() {
        let app_path = PathBuf::from(expand_env(&raw.to_string_lossy()));
        match while_held(|| std::fs::read_to_string(&app_path)) {
            Ok(text) => match load_app_specific_configuration(&text) {
                Ok(rules) => {
                    tracing::info!(
                        path = %app_path.display(),
                        rules = rules.len(),
                        "loaded the application rules"
                    );
                    loaded.app_rules = rules;
                }
                Err(e) => {
                    tracing::warn!(
                        path = %app_path.display(),
                        error = %e,
                        "the application rules could not be parsed"
                    );
                    loaded.app_problem = Some(format!("could not be parsed: {e}"));
                }
            },
            Err(e) => {
                tracing::warn!(
                    path = %app_path.display(),
                    error = %e,
                    "the application rules could not be read"
                );
                loaded.app_problem = Some(format!("could not be read: {e}"));
            }
        }
        loaded.app_path = Some(app_path);
    }

    Ok(loaded)
}

/// Expands the three environment variable spellings a migrated config can carry.
///
/// `$Env:USERPROFILE` is what a config written next to a PowerShell setup uses,
/// `%USERPROFILE%` is what the rest of Windows uses, and `$USERPROFILE` turns up
/// in files that travelled through a shell script. An unset variable is left as
/// it was, so the failure shows up as a path in the log rather than as a
/// mysteriously empty one.
#[must_use]
pub fn expand_env(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;

    while let Some(start) = rest.find(['$', '%']) {
        out.push_str(&rest[..start]);
        rest = &rest[start..];

        let (name, consumed) = if let Some(tail) = rest.strip_prefix('%') {
            match tail.find('%') {
                // `%NAME%`: the marker, the name and the closing marker.
                Some(end) => (&tail[..end], end + 2),
                None => {
                    out.push('%');
                    rest = tail;
                    continue;
                }
            }
        } else {
            let tail = &rest[1..];
            // PowerShell's prefix is case insensitive, so `$ENV:` has to
            // work too. It did not, and the whole path came back unexpanded:
            // the application rule file was simply not found, and that is only
            // a warning, so 363 rules went missing without an error.
            let (tail, marker) = if tail
                .get(..4)
                .is_some_and(|head| head.eq_ignore_ascii_case("env:"))
            {
                (&tail[4..], 5)
            } else {
                (tail, 1)
            };
            let len = tail
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .unwrap_or(tail.len());
            (&tail[..len], marker + len)
        };

        let used = match std::env::var_os(name).filter(|v| !v.is_empty()) {
            Some(value) if !name.is_empty() => {
                out.push_str(&value.to_string_lossy());
                consumed
            }
            // An unset `%NAME%` keeps only its first `%`, so what follows it is still expanded.
            _ if rest.starts_with('%') => {
                out.push('%');
                1
            }
            _ => {
                out.push_str(&rest[..consumed]);
                consumed
            }
        };
        rest = &rest[used..];
    }

    out.push_str(rest);
    out
}

/// Watches a file and turns changes into [`Event::ConfigChanged`].
///
/// The *directory* is watched, not the file: a rename-into-place save would
/// otherwise take the watch with it and the second save would go unnoticed.
///
/// Between the watcher and the window manager sits a thread that collects the
/// burst one save produces and reports it once, after a quarter second of quiet.
/// Counting from the *first* event of a burst instead, and dropping the rest,
/// loses a save that lands just after one: the events that would have reported
/// it were already spent, and nothing comes along later to make up for it.
///
/// The folder can be missing as well. Then the nearest one above it is watched
/// until it appears, see [`crate::folder_watch`].
pub struct ConfigWatcher {
    signals: std::sync::mpsc::Sender<Signal>,
    thread: Option<std::thread::JoinHandle<()>>,
    path: PathBuf,
}

/// What the thread of a [`ConfigWatcher`] is told.
#[derive(Debug, PartialEq, Eq)]
enum Signal {
    /// One of the files changed.
    Changed,
    /// Something happened on the way to the folder.
    Folder,
    Stop,
}

impl Watches for RecommendedWatcher {
    fn watch(&mut self, folder: &Path) -> Result<()> {
        Watcher::watch(self, folder, RecursiveMode::NonRecursive)
            .with_context(|| format!("could not watch {}", folder.display()))
    }

    fn unwatch(&mut self, folder: &Path) {
        if let Err(e) = Watcher::unwatch(self, folder) {
            tracing::debug!(folder = %folder.display(), error = %e, "nothing to stop watching");
        }
    }
}

impl ConfigWatcher {
    /// Starts watching. A missing file is fine, the watch fires when it appears.
    pub fn start(path: PathBuf, tx: EventSender) -> Result<Self> {
        Self::start_watching(path, Vec::new(), tx)
    }

    /// Starts watching a file that may legitimately change its name.
    ///
    /// The hotkey file is read under either of two names, and renaming it from
    /// one to the other is a thing a user does exactly once: the day they stop
    /// carrying a file that was written for something else. Watching only the
    /// name that happened to exist at startup means that rename is the last
    /// event this watcher ever reports.
    pub fn start_any(path: PathBuf, others: Vec<PathBuf>, tx: EventSender) -> Result<Self> {
        Self::start_watching(path, others, tx)
    }

    fn start_watching(path: PathBuf, others: Vec<PathBuf>, tx: EventSender) -> Result<Self> {
        let directory = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        // The way to a relative one would end in the middle.
        let directory = std::path::absolute(&directory).unwrap_or(directory);
        let mut watched = vec![path.clone()];
        watched.extend(others);

        let (signals, received) = std::sync::mpsc::channel();
        let (files, folder, to_thread) = (watched.clone(), directory.clone(), signals.clone());
        let mut watcher =
            notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
                if let Ok(event) = result
                    && let Some(signal) = signal_of(&event, &files, &folder)
                {
                    let _ = to_thread.send(signal);
                }
            })
            .context("could not create a file watcher")?;

        let mut aim = Aim::new(directory.clone());
        if let Err(e) = aim.step(&mut watcher) {
            // Only the folder itself is worth a refused start.
            if directory.is_dir() {
                return Err(e);
            }
            tracing::warn!(error = %e, "could not watch the way to a folder");
        }
        if !aim.has_arrived() {
            let directory = directory.display();
            if aim.is_somewhere() {
                tracing::warn!(%directory, "the folder is not there, the file is watched once it is");
            } else {
                tracing::warn!(%directory, "nothing of this path is there, the file is not watched");
            }
        }

        let reported = path.clone();
        let thread = std::thread::Builder::new()
            .name("mochi-file-watch".into())
            .spawn(move || settle(&received, &tx, &reported, &watched, aim, watcher))
            .context("could not spawn the file watcher thread")?;

        tracing::debug!(path = %path.display(), "watching the configuration");
        Ok(Self {
            signals,
            thread: Some(thread),
            path,
        })
    }

    /// The path being watched.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ConfigWatcher {
    fn drop(&mut self) {
        let _ = self.signals.send(Signal::Stop);
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("the file watcher thread panicked");
        }
    }
}

/// What a change on disk means for the thread, if anything.
///
/// `files` lie in `folder`. The folder above it is watched as well, and a
/// namesake up there is another file.
fn signal_of(event: &notify::Event, files: &[PathBuf], folder: &Path) -> Option<Signal> {
    let moved = matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
    );
    if !moved && !matches!(event.kind, EventKind::Modify(_)) {
        return None;
    }
    let is_above = |path: &Path| match (path.parent(), folder.parent()) {
        (Some(parent), Some(above)) => leads_to(above, parent) && leads_to(parent, above),
        _ => false,
    };
    if event
        .paths
        .iter()
        .any(|path| !is_above(path) && files.iter().any(|file| same_file(path, file)))
    {
        Some(Signal::Changed)
    } else if moved && event.paths.iter().any(|path| leads_to(folder, path)) {
        Some(Signal::Folder)
    } else {
        None
    }
}

/// Reports one change per burst, once the writes have stopped. Owns the
/// watcher, because only this thread may point it somewhere else: from inside
/// its own callback that would wait for itself.
fn settle(
    signals: &std::sync::mpsc::Receiver<Signal>,
    tx: &EventSender,
    path: &Path,
    files: &[PathBuf],
    mut aim: Aim,
    mut watcher: impl Watches,
) {
    // Whether a signal means that one of the files changed, None to stop.
    let mut changed = |signal: Signal| match signal {
        Signal::Stop => None,
        // A file of the same name in a folder on the way is another file.
        Signal::Changed => Some(aim.has_arrived()),
        Signal::Folder => {
            if let Err(e) = aim.step(&mut watcher) {
                tracing::warn!(error = %e, "could not follow the way to a folder");
            }
            // It can have been saved before the folder was watched.
            Some(aim.has_arrived() && files.iter().any(|file| file.is_file()))
        }
    };
    while let Ok(signal) = signals.recv() {
        match changed(signal) {
            None => return,
            Some(false) => continue,
            Some(true) => {}
        }
        // Wait out the rest of the burst. A save that is still in progress
        // keeps extending the quiet period rather than starting a second one.
        while let Ok(signal) = signals.recv_timeout(DEBOUNCE) {
            if changed(signal).is_none() {
                return;
            }
        }
        if tx.send(Event::ConfigChanged(path.to_path_buf())).is_err() {
            return;
        }
    }
}

/// Compares two paths by file name and, when possible, by canonical form.
///
/// `notify` reports paths as the platform hands them over, which on Windows may
/// differ from what the user typed in case and in short-name form.
fn same_file(a: &Path, b: &Path) -> bool {
    match (a.file_name(), b.file_name()) {
        (Some(x), Some(y)) => x.eq_ignore_ascii_case(y),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_explicit_path_wins() {
        let explicit = PathBuf::from(r"D:\somewhere\else.json");
        assert_eq!(resolve_path(Some(&explicit)).unwrap(), explicit);
    }

    #[test]
    fn the_default_is_mochi_json_in_the_user_profile() {
        // Only meaningful when the environment variable is not set, which is
        // the normal case for a developer machine.
        if std::env::var_os(CONFIG_ENV).is_some() {
            return;
        }
        let path = resolve_path(None).unwrap();
        assert_eq!(path.file_name().unwrap(), CONFIG_FILE_NAME);
        assert_eq!(path.parent().unwrap(), user_profile().unwrap());
    }

    #[test]
    fn the_stub_is_valid_json() {
        let value: serde_json::Value = serde_json::from_str(DEFAULT_CONFIG).unwrap();
        assert!(value.is_object());
        assert!(value.get("monitors").is_some());
        assert_eq!(
            value["$schema"],
            "https://portfolio-izanagi.vercel.app/get/mochi/schema.json"
        );
    }

    #[test]
    fn write_default_never_clobbers() {
        let dir = std::env::temp_dir().join(format!("mochi-cfg-{}", std::process::id()));
        let path = dir.join("mochi.json");
        let _ = std::fs::remove_dir_all(&dir);

        assert!(write_default(&path).unwrap(), "first write should happen");
        std::fs::write(&path, "{\"mine\":true}").unwrap();
        assert!(
            !write_default(&path).unwrap(),
            "second write must be skipped"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"mine\":true}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_starting_file_cut_short_leaves_no_file_behind() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("mochi-cfg-cut-{}", std::process::id()));
        let path = dir.join("mochi.json");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // The disk fills up half way through the write.
        let cut = write_whole(&path, |file| {
            file.write_all(&DEFAULT_CONFIG.as_bytes()[..10])?;
            Err(std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                "the disk is full",
            ))
        });
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert!(cut.is_err());
        assert!(
            left.is_empty(),
            "a cut short file stays, and every later start leaves it alone: {left:?}"
        );

        // So the next start writes the whole file, and never over one that is there.
        assert!(write_default(&path).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), DEFAULT_CONFIG);
        std::fs::write(&path, "{\"mine\":true}").unwrap();
        let again = write_whole(&path, |file| file.write_all(b"{}"));
        assert!(!again.unwrap(), "a file that is there was replaced");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"mine\":true}");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_file_loads_the_defaults_instead_of_failing() {
        let loaded = load(Path::new(r"C:\nowhere\at\all\mochi.json")).unwrap();
        assert!(!loaded.present);
        assert!(loaded.app_rules.is_empty());
        assert_eq!(loaded.config, Config::default());
    }

    #[test]
    fn the_real_config_of_this_machine_loads_with_its_rules() {
        let dir = std::env::temp_dir().join(format!("mochi-load-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let apps = dir.join("applications.json");
        std::fs::write(
            &apps,
            r#"{ "$schema": "x", "Meeting": { "ignore": [{ "kind": "Exe", "id": "Meeting.exe" }] } }"#,
        )
        .unwrap();

        let path = dir.join("mochi.json");
        std::fs::write(
            &path,
            format!(
                r#"{{
                  "app_specific_configuration_path": "{}",
                  "window_hiding_behaviour": "Cloak",
                  "cross_monitor_move_behaviour": "Insert",
                  "default_workspace_padding": 14,
                  "default_container_padding": 10,
                  "monitors": [{{ "workspaces": [{{ "name": "1", "layout": "BSP" }}] }}]
                }}"#,
                apps.display().to_string().replace('\\', "\\\\")
            ),
        )
        .unwrap();

        let loaded = load(&path).unwrap();
        assert!(loaded.present);
        assert_eq!(loaded.config.default_workspace_padding, Some(14));
        assert_eq!(loaded.config.default_container_padding, Some(10));
        assert_eq!(loaded.app_path.as_deref(), Some(apps.as_path()));
        assert_eq!(loaded.app_rules.ignore_rules.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_broken_file_is_an_error_rather_than_a_silent_reset() {
        let dir = std::env::temp_dir().join(format!("mochi-broken-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mochi.json");
        std::fs::write(&path, "{ not json").unwrap();
        assert!(load(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `mochi.json` in its own folder naming `apps.json` beside it, and that rule file.
    fn config_with_rule_file(name: &str, rules: &[u8]) -> (PathBuf, PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("mochi-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let apps = dir.join("apps.json");
        std::fs::write(&apps, rules).unwrap();
        let path = dir.join("mochi.json");
        std::fs::write(
            &path,
            format!(
                r#"{{ "app_specific_configuration_path": "{}", "default_workspace_padding": 7 }}"#,
                apps.display().to_string().replace('\\', "\\\\")
            ),
        )
        .unwrap();
        (dir, path, apps)
    }

    const ONE_IGNORE: &[u8] =
        br#"{ "Made Up": { "ignore": [{ "kind": "Exe", "id": "madeup.exe" }] } }"#;

    #[test]
    fn a_rule_file_that_went_bad_keeps_the_rules_last_read_and_says_why() {
        let (dir, path, apps) = config_with_rule_file("rules-gone-bad", ONE_IGNORE);
        let mut first = load(&path).unwrap();
        assert_eq!(first.app_problem, None);
        let last = first.keep_last_read(None);
        assert_eq!(last.as_ref().map(|l| l.rules.ignore_rules.len()), Some(1));

        let half_written = &ONE_IGNORE[..ONE_IGNORE.len() / 2];
        let breakages: [(&str, &dyn Fn()); 3] = [
            ("missing", &|| std::fs::remove_file(&apps).unwrap()),
            ("half written", &|| {
                std::fs::write(&apps, half_written).unwrap()
            }),
            ("a folder, not a file", &|| {
                let _ = std::fs::remove_file(&apps);
                std::fs::create_dir(&apps).unwrap();
            }),
        ];
        for (what, break_it) in breakages {
            let _ = std::fs::remove_dir(&apps);
            std::fs::write(&apps, ONE_IGNORE).unwrap();
            break_it();
            let mut loaded = load(&path).unwrap();
            assert_eq!(loaded.config.default_workspace_padding, Some(7), "{what}");
            assert!(
                loaded.app_problem.is_some(),
                "{what}: no reason for the lost rules"
            );
            let kept = loaded.keep_last_read(last.clone());
            assert_eq!(
                loaded.app_rules.ignore_rules.len(),
                1,
                "{what}: the rules were lost"
            );
            let text = loaded.app_problem_text().unwrap();
            assert!(text.contains(&apps.display().to_string()), "{what}: {text}");
            assert!(
                text.ends_with("the rules last read from it stay in force"),
                "{text}"
            );
            // The same break twice still keeps them.
            let mut again = load(&path).unwrap();
            assert!(again.keep_last_read(kept).is_some(), "{what}, twice");
            assert_eq!(again.app_rules.ignore_rules.len(), 1, "{what}, twice");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rule_file_never_read_or_named_anew_brings_no_old_rules_back() {
        let (dir, path, apps) = config_with_rule_file("rules-other-path", b"{ \"Made Up\": ");
        // A first start with a broken file: nothing to keep, and it says so.
        let mut first = load(&path).unwrap();
        assert!(first.keep_last_read(None).is_none());
        assert!(first.app_rules.is_empty());
        let text = first.app_problem_text().unwrap();
        assert!(text.contains("could not be parsed"), "{text}");
        assert!(text.ends_with("none of its rules are in force"), "{text}");

        // Rules read from another file are not put back for this one.
        let other = AppRules {
            path: dir.join("other.json"),
            rules: load_app_specific_configuration(std::str::from_utf8(ONE_IGNORE).unwrap())
                .unwrap(),
        };
        let mut loaded = load(&path).unwrap();
        assert!(loaded.keep_last_read(Some(other.clone())).is_none());
        assert!(loaded.app_rules.is_empty());
        assert!(!loaded.app_rules_kept);

        // A configuration that names no rule file any more drops them too.
        std::fs::write(&path, "{}").unwrap();
        let mut loaded = load(&path).unwrap();
        let same = AppRules {
            path: apps.clone(),
            ..other
        };
        assert!(loaded.keep_last_read(Some(same)).is_none());
        assert!(loaded.app_rules.is_empty());
        assert_eq!(loaded.app_problem_text(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rule_file_that_reads_replaces_the_rules_last_read() {
        let (dir, path, apps) = config_with_rule_file("rules-replaced", ONE_IGNORE);
        let mut first = load(&path).unwrap();
        let last = first.keep_last_read(None);
        std::fs::write(&apps, "{}").unwrap();
        let mut loaded = load(&path).unwrap();
        let now = loaded.keep_last_read(last);
        assert!(
            loaded.app_rules.is_empty(),
            "an emptied file kept the old rules"
        );
        assert_eq!(now.map(|n| n.rules.len()), Some(0));
        assert_eq!(loaded.app_problem_text(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_variable_name_that_is_not_ascii_does_not_panic() {
        // `$` then three ASCII bytes then a multi-byte character put the
        // fourth byte inside that character, and slicing there panics: at
        // daemon start and again on every config reload.
        for raw in ["$MY_ÖRDNER/x", "$abcä", "$USR😀", "$Zürich", "$"] {
            let _ = expand_env(raw);
        }
    }

    #[test]
    fn every_environment_variable_spelling_expands() {
        let profile = std::env::var("USERPROFILE").unwrap_or_default();
        if profile.is_empty() {
            return;
        }
        for raw in [
            "$Env:USERPROFILE/applications.json",
            "$env:USERPROFILE/applications.json",
            // PowerShell does not care about the case of its own prefix, and
            // an unexpanded path just means the rule file is not found, which
            // is only a warning.
            "$ENV:USERPROFILE/applications.json",
            "$eNv:USERPROFILE/applications.json",
            "%USERPROFILE%/applications.json",
            "$USERPROFILE/applications.json",
        ] {
            assert_eq!(
                expand_env(raw),
                format!("{profile}/applications.json"),
                "for {raw}"
            );
        }
    }

    #[test]
    fn an_unset_variable_and_a_lone_marker_are_left_alone() {
        assert_eq!(
            expand_env("$Env:MOCHI_NOT_SET_ANYWHERE/x"),
            "$Env:MOCHI_NOT_SET_ANYWHERE/x"
        );
        assert_eq!(
            expand_env("%MOCHI_NOT_SET_ANYWHERE%"),
            "%MOCHI_NOT_SET_ANYWHERE%"
        );
        assert_eq!(expand_env("100% done"), "100% done");
        assert_eq!(
            expand_env(r"C:\Users\x\mochi.json"),
            r"C:\Users\x\mochi.json"
        );
        assert_eq!(expand_env(""), "");
    }

    #[test]
    fn a_percent_sign_that_names_no_variable_keeps_what_follows() {
        let profile = std::env::var("USERPROFILE").unwrap_or_default();
        if profile.is_empty() {
            return;
        }
        assert_eq!(
            expand_env("5%/$USERPROFILE/a%b"),
            format!("5%/{profile}/a%b")
        );
        assert_eq!(
            expand_env("%MOCHI_NOT_SET_ANYWHERE%USERPROFILE%/x"),
            format!("%MOCHI_NOT_SET_ANYWHERE{profile}/x")
        );
    }

    #[test]
    fn a_file_another_program_holds_for_a_moment_is_still_read() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = std::env::temp_dir().join(format!("mochi-held-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mochi.json");
        std::fs::write(&path, r#"{ "default_workspace_padding": 7 }"#).unwrap();

        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            drop(held);
        });
        let loaded = load(&path).unwrap();
        release.join().unwrap();
        assert_eq!(loaded.config.default_workspace_padding, Some(7));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_matching_ignores_case_and_directory() {
        assert!(same_file(
            Path::new(r"C:\Users\x\MOCHI.JSON"),
            Path::new(r"C:\Users\x\mochi.json")
        ));
        assert!(!same_file(
            Path::new(r"C:\Users\x\other.json"),
            Path::new(r"C:\Users\x\mochi.json")
        ));
    }

    #[test]
    fn a_change_on_disk_reaches_the_channel() {
        let dir = std::env::temp_dir().join(format!("mochi-watch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mochi.json");
        std::fs::write(&path, "{}").unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let watcher = ConfigWatcher::start(path.clone(), tx).unwrap();
        assert_eq!(watcher.path(), path);

        std::fs::write(&path, "{\"changed\":true}").unwrap();
        let event = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("a write should be noticed");
        match event {
            Event::ConfigChanged(p) => assert_eq!(p, path),
            other => panic!("unexpected event: {other:?}"),
        }

        drop(watcher);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_saves_in_quick_succession_do_not_lose_the_second() {
        // The bug this covers: a debounce that counts from the first event of a
        // burst and drops the rest will drop a real save that lands just after
        // one, and nothing comes along later to report it. The desktop is then
        // running the file before last, with no sign that anything went wrong.
        let dir = std::env::temp_dir().join(format!("mochi-burst-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mochi.json");
        std::fs::write(&path, "{}").unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let watcher = ConfigWatcher::start(path.clone(), tx).unwrap();

        std::fs::write(&path, "{\"first\":true}").unwrap();
        std::thread::sleep(DEBOUNCE / 5);
        std::fs::write(&path, "{\"second\":true}").unwrap();

        rx.recv_timeout(std::time::Duration::from_secs(10))
            .expect("the burst should be reported");
        // Whatever the watcher reported, the file it points at has to be the
        // one that was written last.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"second\":true}");

        // And a save after the burst is still noticed, rather than the thread
        // having gone away with it.
        std::fs::write(&path, "{\"third\":true}").unwrap();
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .expect("a later save should be reported too");

        drop(watcher);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_explicit_hotkey_path_wins() {
        let explicit = PathBuf::from(r"D:\somewhere\keys");
        assert_eq!(resolve_hotkeys_path(Some(&explicit)).unwrap(), explicit);
    }

    #[test]
    fn the_default_hotkey_path_sits_under_the_user_profile() {
        if std::env::var_os(HOTKEYS_ENV).is_some() {
            return;
        }
        let path = resolve_hotkeys_path(None).unwrap();
        let directory = path.parent().unwrap();
        assert!(path.starts_with(user_profile().unwrap()));
        assert_eq!(directory.file_name().unwrap(), "mochi");
        // Either the preferred name or the one a migrated setup still uses.
        let name = path.file_name().unwrap();
        assert!(
            name == HOTKEYS_PATH[2] || name == HOTKEYS_LEGACY_FILE_NAME,
            "unexpected hotkey file name: {name:?}"
        );
    }

    #[test]
    fn the_default_hotkeys_parse_and_bind_every_command_group() {
        let (bindings, errors) = mochi_hotkey::Bindings::parse_lossy(mochi_hotkey::DEFAULT);
        assert!(
            errors.is_empty(),
            "the shipped hotkeys do not parse: {errors:?}"
        );

        let bound = |text: &str| {
            bindings
                .get(text.parse().expect("the test spells its triggers right"))
                .map(|binding| binding.action.clone())
        };
        assert_eq!(
            bound("alt + shift + g"),
            Some(mochi_hotkey::Action::Command(
                mochi_client::Command::ToggleGameMode
            ))
        );
        assert_eq!(
            bound("alt + 3"),
            Some(mochi_hotkey::Action::Command(
                mochi_client::Command::FocusWorkspace { index: 2 }
            ))
        );
        assert!(bound("alt + shift + 9").is_some());
    }

    #[test]
    fn a_hotkey_file_with_one_bad_line_still_binds_the_rest() {
        let dir = std::env::temp_dir().join(format!("mochi-keys-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hotkeys");
        std::fs::write(&path, "alt + h : focus left\nalt + nosuchkey : retile\n").unwrap();

        let (bindings, errors) = load_hotkeys(&path);
        assert_eq!(bindings.len(), 1);
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0].contains("nosuchkey"),
            "unhelpful error: {errors:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A UTF-16 file with its byte order mark, then one with a Windows-1252 byte.
    fn not_utf8(utf16_text: &str, cp1252: &[u8]) -> [(&'static str, Vec<u8>); 2] {
        let utf16 = [0xFF, 0xFE]
            .into_iter()
            .chain(utf16_text.encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        [("utf16", utf16), ("cp1252", cp1252.to_vec())]
    }

    fn says_to_save_as_utf8(path: &Path, message: &str) {
        assert!(
            message.starts_with(&path.display().to_string()),
            "{message}"
        );
        assert!(message.ends_with("save it as UTF-8."), "{message}");
        assert!(!message.contains("stream did not contain"), "{message}");
        assert!(!message.contains(". "), "not one sentence: {message}");
    }

    #[test]
    fn a_hotkey_file_that_is_not_utf8_says_to_save_it_as_utf8() {
        let dir = std::env::temp_dir().join(format!("mochi-utfkeys-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, bytes) in not_utf8(
            "alt + h : focus left\n",
            b"# caf\xe9\nalt + h : focus left\n",
        ) {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            let (bindings, errors) = load_hotkeys(&path);
            assert_eq!(bindings.len(), 3, "only the way out is bound");
            assert_eq!(errors.len(), 1, "{errors:?}");
            says_to_save_as_utf8(&path, &errors[0]);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_config_file_that_is_not_utf8_says_to_save_it_as_utf8() {
        let dir = std::env::temp_dir().join(format!("mochi-utfconfig-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, bytes) in not_utf8(
            "{ \"border\": true }\n",
            b"{ \"app_specific_configuration_path\": \"C:/Users/Andr\xe9/apps.json\" }\n",
        ) {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            // Formatted as `reload-configuration` answers it.
            let error = format!("{:#}", load(&path).unwrap_err());
            says_to_save_as_utf8(&path, &error);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_hotkey_file_is_not_an_error() {
        let (_, errors) = load_hotkeys(Path::new(r"D:\no\such\hotkeys"));
        assert!(errors.is_empty());
    }

    #[test]
    fn a_missing_hotkey_file_still_binds_the_way_out() {
        let (bindings, _) = load_hotkeys(Path::new(r"D:\no\such\hotkeys"));
        let bound = |text: &str| {
            bindings
                .get(
                    text.parse::<mochi_hotkey::Trigger>()
                        .expect("spelled right"),
                )
                .map(|binding| binding.source.clone())
        };
        assert_eq!(bound("pause").as_deref(), Some("toggle-pause"));
        assert_eq!(bound("alt + f12").as_deref(), Some("toggle-pause"));
        assert_eq!(bound("alt + shift + e").as_deref(), Some("stop"));
        assert_eq!(bindings.len(), 3);
    }

    #[test]
    fn an_empty_hotkey_file_binds_no_key() {
        let path = std::env::temp_dir().join(format!("mochi-keys-empty-{}", std::process::id()));
        std::fs::write(&path, "").unwrap();
        let (bindings, errors) = load_hotkeys(&path);
        let _ = std::fs::remove_file(&path);
        assert!(bindings.is_empty());
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn the_shipped_hotkeys_are_written_once_and_never_clobbered() {
        let dir = std::env::temp_dir().join(format!("mochi-keys-write-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join(".config").join("mochi").join("hotkeys");

        assert!(write_default_hotkeys(&path).unwrap());
        std::fs::write(&path, "alt + h : retile\n").unwrap();
        assert!(!write_default_hotkeys(&path).unwrap());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "alt + h : retile\n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    struct Nothing;

    impl Watches for Nothing {
        fn watch(&mut self, _folder: &Path) -> Result<()> {
            Ok(())
        }
        fn unwatch(&mut self, _folder: &Path) {}
    }

    #[test]
    fn only_the_files_and_the_way_to_them_are_told_to_the_thread() {
        use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
        let folder = Path::new("/home/a/.config/mochi");
        let files = [folder.join("hotkeys"), folder.join("whkdrc")];
        let create = EventKind::Create(CreateKind::Any);
        let write = EventKind::Modify(ModifyKind::Any);
        let rename = EventKind::Modify(ModifyKind::Name(RenameMode::Any));
        for (kind, path, expected) in [
            (
                write,
                "/home/a/.config/mochi/hotkeys",
                Some(Signal::Changed),
            ),
            (
                rename,
                "/home/a/.config/mochi/whkdrc",
                Some(Signal::Changed),
            ),
            (create, "/home/a/.config/hotkeys", None),
            (create, "/home/a/.config", Some(Signal::Folder)),
            (rename, "/home/a/.config/mochi", Some(Signal::Folder)),
            (
                EventKind::Remove(RemoveKind::Any),
                "/home/a/.config/mochi",
                Some(Signal::Folder),
            ),
            // Every file made in a folder also changes the folder.
            (write, "/home/a/.config/mochi", None),
            (create, "/home/a/notes.txt", None),
        ] {
            let event = notify::Event::new(kind).add_path(path.into());
            assert_eq!(
                signal_of(&event, &files, folder),
                expected,
                "{kind:?} {path}"
            );
        }
    }

    #[test]
    fn a_file_saved_with_its_folder_is_reported_once() {
        let root = std::env::temp_dir().join(format!("mochi-signals-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let folder = root.join("mochi");
        let file = folder.join("hotkeys");
        let mut aim = Aim::new(folder.clone());
        aim.step(&mut Nothing).unwrap();
        let (signals, received) = std::sync::mpsc::channel();
        let (tx, rx) = std::sync::mpsc::channel();
        let path = file.clone();
        let thread = std::thread::spawn(move || {
            settle(
                &received,
                &tx,
                &path,
                std::slice::from_ref(&path),
                aim,
                Nothing,
            );
        });
        // A namesake above it, while the folder is still missing.
        signals.send(Signal::Changed).unwrap();
        assert!(rx.recv_timeout(DEBOUNCE * 2).is_err(), "another file");

        std::fs::create_dir(&folder).unwrap();
        std::fs::write(&file, "alt + h : retile").unwrap();
        signals.send(Signal::Folder).unwrap();
        signals.send(Signal::Changed).unwrap();
        assert!(rx.recv_timeout(DEBOUNCE * 8).is_ok(), "nobody was told");
        assert!(rx.recv_timeout(DEBOUNCE * 2).is_err(), "told twice");
        signals.send(Signal::Stop).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_hotkey_folder_made_after_the_start_is_watched() {
        let root = std::env::temp_dir().join(format!("mochi-latedir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join(".config").join("mochi").join("hotkeys");
        let (tx, rx) = std::sync::mpsc::channel();
        let watcher = ConfigWatcher::start_any(path.clone(), Vec::new(), tx).unwrap();
        std::fs::write(root.join("notes.txt"), "not ours").unwrap();
        assert!(
            rx.recv_timeout(DEBOUNCE * 4).is_err(),
            "woken by a stranger"
        );

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "alt + h : retile").unwrap();
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .expect("the first save should be noticed");
        std::fs::write(&path, "alt + j : retile").unwrap();
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .expect("and the next one");
        assert!(rx.recv_timeout(DEBOUNCE * 4).is_err(), "told twice");

        std::fs::remove_dir_all(root.join(".config")).unwrap();
        while rx.recv_timeout(std::time::Duration::from_secs(1)).is_ok() {}
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "alt + k : retile").unwrap();
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .expect("the folder was made again");
        drop(watcher);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_hotkey_file_whose_folder_is_not_there_does_not_stop_the_start() {
        let dir = std::env::temp_dir().join(format!("mochi-nodir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join(".config").join("mochi").join("hotkeys");
        let (tx, _rx) = std::sync::mpsc::channel();
        let watcher = ConfigWatcher::start_any(path, Vec::new(), tx);
        assert!(watcher.is_ok(), "{:#}", watcher.err().unwrap());
    }
}
