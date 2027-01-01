//! Matching rules for deciding what to do with a window.
//!
//! The JSON shape is the one of the existing config format, so `ignore_rules`
//! and friends copy across from an existing config file unchanged:
//!
//! ```json
//! { "kind": "Exe", "id": "backdrop64.exe", "matching_strategy": "Equals" }
//! ```
//!
//! A rule can also be an array of those objects, in which case every element
//! has to match. That is how the community `applications.json` expresses rules
//! like "class equals X **and** title does not contain Y".

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// The piece of window metadata a rule looks at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
pub enum ApplicationIdentifier {
    /// The file name of the owning executable, for example `browser.exe`.
    Exe,
    /// The Win32 window class.
    Class,
    /// The window title.
    Title,
    /// The full path of the owning executable.
    Path,
}

impl std::fmt::Display for ApplicationIdentifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exe => f.write_str("Exe"),
            Self::Class => f.write_str("Class"),
            Self::Title => f.write_str("Title"),
            Self::Path => f.write_str("Path"),
        }
    }
}

/// How the rule's `id` is compared against the window's value.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
pub enum MatchingStrategy {
    /// The compatibility fallback used by older rule files.
    ///
    /// The identifier has to describe the whole value: it matches when it is
    /// equal to the value, or when it is a regular expression that matches the
    /// value from end to end. An identifier that carries regex punctuation but
    /// was meant literally, like `LOOKUP_(1.5a)`, therefore still matches.
    #[default]
    Legacy,
    /// Exact. Byte exact for `Class` and `Title`, and case insensitive for
    /// `Exe` and `Path`, which Windows itself compares case insensitively.
    Equals,
    /// Anything but an exact match.
    DoesNotEqual,
    /// The value begins with the identifier.
    StartsWith,
    /// The value does not begin with the identifier.
    DoesNotStartWith,
    /// The value ends with the identifier.
    EndsWith,
    /// The value does not end with the identifier.
    DoesNotEndWith,
    /// The identifier appears somewhere in the value.
    Contains,
    /// The identifier appears nowhere in the value.
    DoesNotContain,
    /// The identifier is a regular expression that matches somewhere in the value.
    Regex,
}

/// One condition: look at `kind`, compare it with `id` using `matching_strategy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(remote = "Self")]
pub struct IdWithIdentifier {
    /// Which piece of metadata to look at.
    pub kind: ApplicationIdentifier,
    /// The value to compare against.
    pub id: String,
    /// How to compare. Missing means [`MatchingStrategy::Legacy`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matching_strategy: Option<MatchingStrategy>,
}

object_only!(IdWithIdentifier, ApplicationRules, LegacyApplicationEntry);

impl IdWithIdentifier {
    /// A new condition.
    #[must_use]
    pub fn new(
        kind: ApplicationIdentifier,
        id: impl Into<String>,
        matching_strategy: MatchingStrategy,
    ) -> Self {
        Self {
            kind,
            id: id.into(),
            matching_strategy: Some(matching_strategy),
        }
    }

    /// The strategy, defaulting to [`MatchingStrategy::Legacy`].
    #[must_use]
    pub fn strategy(&self) -> MatchingStrategy {
        self.matching_strategy.unwrap_or_default()
    }

    /// Checks the condition against a window.
    ///
    /// An empty `id` never matches. It would otherwise be a wildcard for
    /// `StartsWith`, `EndsWith`, `Contains` and `Regex`, so a single empty
    /// entry in `ignore_rules` would switch the whole window manager off.
    ///
    /// `Exe` and `Path` are compared without regard to Unicode case, the way
    /// Windows compares file names, so `chat.exe` in a hand written rule
    /// finds the real `Chat.exe`. `Class` and `Title` stay byte exact.
    #[must_use]
    pub fn matches(&self, window: &WindowInfo<'_>) -> bool {
        if self.id.is_empty() {
            return false;
        }
        let raw = window.value_for(self.kind);
        // An identity that could not be READ decides nothing, either way.
        //
        // `exe` and `path` come back empty when the owning process could not be
        // opened, which is what an elevated program or an anti-cheat-protected
        // game looks like from a normal-integrity process. Empty there means
        // unknown, not "the empty string", and treating it as a value makes
        // every negative strategy true: `DoesNotContain` against a window with
        // no path matched unconditionally, so one negative entry in
        // `manage_rules` was a silent wildcard that managed every such window,
        // and the matching ignore rule could never fire on the one it was
        // written for.
        //
        // A `title` or a `class` may legitimately be empty, and an empty title
        // really is the window's title, so those are left to compare as they
        // are.
        if raw.is_empty() && unknowable_when_empty(self.kind) {
            return false;
        }
        let fold = folds_case(self.kind);
        let value = fold_case(raw, fold);
        let mut id = fold_case(&self.id, fold);
        // Windows reports a path with backslashes; a hand written one may have the others.
        if self.kind == ApplicationIdentifier::Path && id.contains('/') {
            id = Cow::Owned(id.replace('/', "\\"));
        }
        let (value, id) = (value.as_ref(), id.as_ref());
        match self.strategy() {
            MatchingStrategy::Equals => value == id,
            MatchingStrategy::DoesNotEqual => value != id,
            MatchingStrategy::StartsWith => value.starts_with(id),
            MatchingStrategy::DoesNotStartWith => !value.starts_with(id),
            MatchingStrategy::EndsWith => value.ends_with(id),
            MatchingStrategy::DoesNotEndWith => !value.ends_with(id),
            MatchingStrategy::Contains => value.contains(id),
            MatchingStrategy::DoesNotContain => !value.contains(id),
            MatchingStrategy::Regex => regex_matches(&self.pattern(), raw),
            // Exact first, because that is what a legacy id nearly always
            // means, and only then the anchored regular expression. A legacy
            // id that carries punctuation but was meant literally still
            // matches, which the other honest option, anchoring alone, would
            // not do: `LOOKUP_(1.5a)` anchored is still a capture group
            // and a `.` that eats any character.
            MatchingStrategy::Legacy => {
                value == id || (looks_like_regex(&self.id) && regex_matches(&self.pattern(), raw))
            }
        }
    }

    /// The regular expression this condition compiles, if it uses one.
    ///
    /// `Legacy` is anchored so an id describes the whole value rather than a
    /// part of it, and both forms fold case for the identifiers Windows itself
    /// treats case insensitively.
    fn pattern(&self) -> String {
        let flag = if folds_case(self.kind) { "(?i)" } else { "" };
        match self.strategy() {
            MatchingStrategy::Legacy => format!("{flag}^(?:{})$", self.id),
            _ => format!("{flag}{}", self.id),
        }
    }

    /// Reports a rule that cannot do what it says, so a config reload can drop
    /// it and warn about it.
    ///
    /// A `Legacy` id that does not compile is not an error: it falls back to an
    /// exact comparison, which is what such an id nearly always meant.
    ///
    /// # Errors
    ///
    /// Returns [`Error::EmptyRuleId`] for an empty `id` and
    /// [`Error::InvalidRegex`] when the strategy is [`MatchingStrategy::Regex`]
    /// and `id` does not compile.
    pub fn validate(&self) -> Result<()> {
        if self.id.is_empty() {
            return Err(Error::EmptyRuleId { kind: self.kind });
        }
        if self.strategy() == MatchingStrategy::Regex {
            let pattern = self.pattern();
            if compile(&pattern).is_none() {
                return Err(Error::InvalidRegex {
                    pattern: self.id.clone(),
                    message: regex::Regex::new(&pattern)
                        .err()
                        .map_or_else(|| "unknown".to_string(), |e| complaint(&e.to_string())),
                });
            }
        }
        Ok(())
    }
}

/// A rule: either one condition or a set of conditions that all have to hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum MatchingRule {
    /// A single condition.
    Simple(IdWithIdentifier),
    /// Several conditions, combined with a logical and.
    Composite(Vec<IdWithIdentifier>),
}

// Read by hand rather than untagged: an untagged enum reads the whole value
// before it tries a variant, so a mistake inside a rule was reported after it,
// on the next rule's line, and without saying what the mistake was.
impl<'de> Deserialize<'de> for MatchingRule {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct RuleVisitor;

        impl<'de> serde::de::Visitor<'de> for RuleVisitor {
            type Value = MatchingRule;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a rule object with a kind and an id, or a list of rule objects")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<MatchingRule, A::Error> {
                IdWithIdentifier::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(MatchingRule::Simple)
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                seq: A,
            ) -> std::result::Result<MatchingRule, A::Error> {
                Vec::deserialize(serde::de::value::SeqAccessDeserializer::new(seq))
                    .map(MatchingRule::Composite)
            }
        }

        deserializer.deserialize_any(RuleVisitor)
    }
}

impl MatchingRule {
    /// A single-condition rule.
    #[must_use]
    pub fn simple(
        kind: ApplicationIdentifier,
        id: impl Into<String>,
        matching_strategy: MatchingStrategy,
    ) -> Self {
        Self::Simple(IdWithIdentifier::new(kind, id, matching_strategy))
    }

    /// Checks the rule against a window.
    ///
    /// An empty composite rule never matches.
    #[must_use]
    pub fn matches(&self, window: &WindowInfo<'_>) -> bool {
        match self {
            Self::Simple(id) => id.matches(window),
            Self::Composite(ids) => !ids.is_empty() && ids.iter().all(|id| id.matches(window)),
        }
    }

    /// The conditions this rule is made of.
    #[must_use]
    pub fn conditions(&self) -> &[IdWithIdentifier] {
        match self {
            Self::Simple(id) => std::slice::from_ref(id),
            Self::Composite(ids) => ids,
        }
    }

    /// Reports the first broken regular expression in the rule.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidRegex`] when a condition's pattern does not compile,
    /// and [`Error::EmptyRule`] for an empty composite rule.
    pub fn validate(&self) -> Result<()> {
        if self.conditions().is_empty() {
            return Err(Error::EmptyRule);
        }
        self.conditions()
            .iter()
            .try_for_each(IdWithIdentifier::validate)
    }
}

/// The last line of the regex library's error, which is the complaint: the lines above it draw the pattern again.
fn complaint(text: &str) -> String {
    let last = text.trim_end().rsplit('\n').next().unwrap_or(text);
    last.strip_prefix("error: ").unwrap_or(last).to_string()
}

/// The metadata of one window, borrowed for the length of a rule check.
///
/// Build it by hand in the daemon or with [`crate::model::Window::info`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WindowInfo<'a> {
    /// The window title.
    pub title: &'a str,
    /// The Win32 window class.
    pub class: &'a str,
    /// The file name of the owning executable.
    pub exe: &'a str,
    /// The full path of the owning executable.
    pub path: &'a str,
}

impl<'a> WindowInfo<'a> {
    /// All four fields at once.
    #[must_use]
    pub const fn new(title: &'a str, class: &'a str, exe: &'a str, path: &'a str) -> Self {
        Self {
            title,
            class,
            exe,
            path,
        }
    }

    /// The value a rule of that kind compares against.
    #[must_use]
    pub const fn value_for(&self, kind: ApplicationIdentifier) -> &'a str {
        match kind {
            ApplicationIdentifier::Exe => self.exe,
            ApplicationIdentifier::Class => self.class,
            ApplicationIdentifier::Title => self.title,
            ApplicationIdentifier::Path => self.path,
        }
    }
}

/// `true` when any rule in the list matches.
#[must_use]
pub fn matches_any(rules: &[MatchingRule], window: &WindowInfo<'_>) -> bool {
    rules.iter().any(|rule| rule.matches(window))
}

/// Every rule list the window manager consults, in one place.
///
/// The field names are the existing config keys so a config migrates without
/// renaming anything.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct RuleSets {
    /// Windows that are never touched at all.
    pub ignore_rules: Vec<MatchingRule>,
    /// The subset of [`RuleSets::ignore_rules`] the user wrote themselves, in
    /// their own configuration file, as opposed to a community rule file they
    /// merely pointed at.
    ///
    /// These cannot be overridden by a manage rule. A community file is
    /// thousands of lines written for everybody, and it uses a broad ignore
    /// with a narrow manage to rescue an application's main window; that idiom
    /// is why a manage rule beats an ignore rule at all. But the same mechanism
    /// would let a stranger's manage rule cancel the one line the user wrote to
    /// keep their games off the tiling grid, and being overruled on your own
    /// machine by a file you did not write is not a trade anybody would accept.
    /// Your own configuration is the last word.
    pub own_ignore_rules: Vec<MatchingRule>,
    /// Windows that are managed even though the usual heuristics say no.
    pub manage_rules: Vec<MatchingRule>,
    /// Windows that are managed but never tiled.
    pub floating_applications: Vec<MatchingRule>,
    /// Applications that keep a hidden window alive in the tray, so a
    /// destroyed window does not mean the app is gone.
    pub tray_and_multi_window_applications: Vec<MatchingRule>,
    /// Applications that reuse one window and only change its title, so the
    /// daemon has to listen for name changes to spot a new document.
    pub object_name_change_applications: Vec<MatchingRule>,
    /// Applications whose border sits outside the window rectangle.
    pub border_overflow_applications: Vec<MatchingRule>,
    /// Layered windows that should be managed anyway.
    pub layered_whitelist: Vec<MatchingRule>,
    /// Windows that must never be made transparent.
    pub transparency_ignore_rules: Vec<MatchingRule>,
    /// Applications that need an extra beat before their window is ready.
    pub slow_application_identifiers: Vec<MatchingRule>,
    /// Windows that are tiled like any other even when they go fullscreen.
    pub fullscreen_passthrough_ignore_rules: Vec<MatchingRule>,
}

/// What the window manager should do with a window, according to the rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RuleDecision {
    /// Leave the window completely alone.
    Ignore,
    /// Manage it, but keep it floating.
    Float,
    /// Manage and tile it.
    Tile,
}

impl RuleSets {
    /// An empty set of rules.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Merges `other` into `self`, appending every list.
    pub fn extend(&mut self, other: RuleSets) {
        self.ignore_rules.extend(other.ignore_rules);
        // Deliberately not extended: what arrives through here is a community
        // rule file, and only the user's own file speaks with that authority.
        // See [`RuleSets::own_ignore_rules`].
        self.manage_rules.extend(other.manage_rules);
        self.floating_applications
            .extend(other.floating_applications);
        self.tray_and_multi_window_applications
            .extend(other.tray_and_multi_window_applications);
        self.object_name_change_applications
            .extend(other.object_name_change_applications);
        self.border_overflow_applications
            .extend(other.border_overflow_applications);
        self.layered_whitelist.extend(other.layered_whitelist);
        self.transparency_ignore_rules
            .extend(other.transparency_ignore_rules);
        self.slow_application_identifiers
            .extend(other.slow_application_identifiers);
        self.fullscreen_passthrough_ignore_rules
            .extend(other.fullscreen_passthrough_ignore_rules);
    }

    /// `true` when no list holds a rule.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ignore_rules.is_empty()
            && self.manage_rules.is_empty()
            && self.floating_applications.is_empty()
            && self.tray_and_multi_window_applications.is_empty()
            && self.object_name_change_applications.is_empty()
            && self.border_overflow_applications.is_empty()
            && self.layered_whitelist.is_empty()
            && self.transparency_ignore_rules.is_empty()
            && self.slow_application_identifiers.is_empty()
            && self.fullscreen_passthrough_ignore_rules.is_empty()
    }

    /// The number of rules across every list.
    #[must_use]
    pub fn len(&self) -> usize {
        self.ignore_rules.len()
            + self.manage_rules.len()
            + self.floating_applications.len()
            + self.tray_and_multi_window_applications.len()
            + self.object_name_change_applications.len()
            + self.border_overflow_applications.len()
            + self.layered_whitelist.len()
            + self.transparency_ignore_rules.len()
            + self.slow_application_identifiers.len()
            + self.fullscreen_passthrough_ignore_rules.len()
    }

    /// `true` when an ignore rule matches.
    #[must_use]
    pub fn should_ignore(&self, window: &WindowInfo<'_>) -> bool {
        matches_any(&self.ignore_rules, window)
    }

    /// `true` when the window should stay opaque instead of being faded.
    #[must_use]
    pub fn should_stay_opaque(&self, window: &WindowInfo<'_>) -> bool {
        matches_any(&self.transparency_ignore_rules, window)
    }

    /// `true` when the window is tiled even while it covers its monitor.
    #[must_use]
    pub fn keeps_fullscreen_tiled(&self, window: &WindowInfo<'_>) -> bool {
        matches_any(&self.fullscreen_passthrough_ignore_rules, window)
    }

    /// `true` when a manage rule forces the window to be managed.
    #[must_use]
    pub fn should_manage(&self, window: &WindowInfo<'_>) -> bool {
        matches_any(&self.manage_rules, window)
    }

    /// `true` when the window should be managed but left floating.
    #[must_use]
    pub fn should_float(&self, window: &WindowInfo<'_>) -> bool {
        matches_any(&self.floating_applications, window)
    }

    /// `true` when the application keeps windows alive in the tray.
    #[must_use]
    pub fn is_tray_or_multi_window(&self, window: &WindowInfo<'_>) -> bool {
        matches_any(&self.tray_and_multi_window_applications, window)
    }

    /// `true` when the application reuses a window and only changes its title.
    #[must_use]
    pub fn changes_object_name(&self, window: &WindowInfo<'_>) -> bool {
        matches_any(&self.object_name_change_applications, window)
    }

    /// `true` when the application needs an extra beat before its window is ready.
    #[must_use]
    pub fn is_slow(&self, window: &WindowInfo<'_>) -> bool {
        matches_any(&self.slow_application_identifiers, window)
    }

    /// The verdict for a window.
    ///
    /// The ladder, from the top:
    ///
    /// 1. An `ignore_rules` entry from the user's own configuration file is
    ///    final. Nothing overrides it, see [`RuleSets::own_ignore_rules`].
    /// 2. A `manage_rules` entry wins over every other `ignore_rules` entry. Rule
    ///    files are written in the "broad ignore, narrow manage" idiom: an
    ///    application drops a whole class or executable and then names the one
    ///    window it wants back, and both rules match that window. A manage rule
    ///    is the only rule a user writes to say "this window, specifically,
    ///    yes", so it has to be able to say it. Keep manage rules narrow: a
    ///    broad one now defeats an ignore rule that was meant to hold.
    /// 3. Otherwise an `ignore_rules` entry means the window is left alone.
    /// 4. A window that is managed floats when a `floating_applications` entry
    ///    matches. Floating is a kind of managing, so a manage rule does not
    ///    override it.
    /// 5. Everything else is tiled.
    #[must_use]
    pub fn decide(&self, window: &WindowInfo<'_>) -> RuleDecision {
        // The user's own ignore is final; every other ignore yields to a
        // manage rule naming the same window.
        let ignored = matches_any(&self.own_ignore_rules, window)
            || (self.should_ignore(window) && !self.should_manage(window));
        if ignored {
            RuleDecision::Ignore
        } else if self.should_float(window) {
            RuleDecision::Float
        } else {
            RuleDecision::Tile
        }
    }

    /// Reports every rule that cannot do what it says: a broken regular
    /// expression, an empty identifier, or an empty list.
    ///
    /// The rules stay in place. Use [`RuleSets::drop_invalid`] to remove them.
    #[must_use]
    pub fn validate(&self) -> Vec<Error> {
        self.lists()
            .into_iter()
            .flatten()
            .filter_map(|rule| rule.validate().err())
            .collect()
    }

    /// Removes every rule [`RuleSets::validate`] complains about and returns
    /// the complaints.
    ///
    /// A rule with a broken regular expression can never match, and one with an
    /// empty identifier would match everything, so keeping either only means
    /// carrying a rule that lies about what it does. Dropping them is what the
    /// daemon already tells the user it does.
    pub fn drop_invalid(&mut self) -> Vec<Error> {
        let mut errors = Vec::new();
        for list in self.lists_mut() {
            list.retain(|rule| match rule.validate() {
                Ok(()) => true,
                Err(error) => {
                    errors.push(error);
                    false
                }
            });
        }
        errors
    }

    fn lists(&self) -> [&Vec<MatchingRule>; 10] {
        [
            &self.ignore_rules,
            &self.manage_rules,
            &self.floating_applications,
            &self.tray_and_multi_window_applications,
            &self.object_name_change_applications,
            &self.border_overflow_applications,
            &self.layered_whitelist,
            &self.transparency_ignore_rules,
            &self.slow_application_identifiers,
            &self.fullscreen_passthrough_ignore_rules,
        ]
    }

    fn lists_mut(&mut self) -> [&mut Vec<MatchingRule>; 10] {
        [
            &mut self.ignore_rules,
            &mut self.manage_rules,
            &mut self.floating_applications,
            &mut self.tray_and_multi_window_applications,
            &mut self.object_name_change_applications,
            &mut self.border_overflow_applications,
            &mut self.layered_whitelist,
            &mut self.transparency_ignore_rules,
            &mut self.slow_application_identifiers,
            &mut self.fullscreen_passthrough_ignore_rules,
        ]
    }
}

// ---------------------------------------------------------------------------
// applications.json
// ---------------------------------------------------------------------------

/// The rule lists one application contributes, in the current
/// `applications.json` shape.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
#[serde(remote = "Self")]
pub struct ApplicationRules {
    /// Goes into [`RuleSets::ignore_rules`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ignore: Vec<MatchingRule>,
    /// Goes into [`RuleSets::manage_rules`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub manage: Vec<MatchingRule>,
    /// Goes into [`RuleSets::floating_applications`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub floating: Vec<MatchingRule>,
    /// Goes into [`RuleSets::tray_and_multi_window_applications`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tray_and_multi_window: Vec<MatchingRule>,
    /// Goes into [`RuleSets::object_name_change_applications`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub object_name_change: Vec<MatchingRule>,
    /// Goes into [`RuleSets::border_overflow_applications`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub border_overflow: Vec<MatchingRule>,
    /// Goes into [`RuleSets::layered_whitelist`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub layered: Vec<MatchingRule>,
    /// Goes into [`RuleSets::transparency_ignore_rules`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub transparency_ignore: Vec<MatchingRule>,
    /// Goes into [`RuleSets::slow_application_identifiers`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub slow_application: Vec<MatchingRule>,
}

/// One entry of the older `applications.json`, which was an array.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(remote = "Self")]
pub struct LegacyApplicationEntry {
    /// The application's display name. Not used for matching.
    #[serde(default)]
    pub name: String,
    /// The condition that identifies the application.
    pub identifier: IdWithIdentifier,
    /// Which lists the identifier joins. Empty means `ignore`.
    #[serde(default)]
    pub options: Vec<LegacyApplicationOption>,
    /// Extra conditions that make a window float.
    #[serde(default)]
    pub float_identifiers: Vec<IdWithIdentifier>,
}

/// The option strings the older `applications.json` used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum LegacyApplicationOption {
    /// Do not touch the window.
    Ignore,
    /// Manage it even though the heuristics say no.
    ForceManage,
    /// Manage it but keep it floating.
    Float,
    /// The application reuses one window and changes its title.
    ObjectNameChange,
    /// The application keeps a hidden window alive in the tray.
    TrayAndMultiWindow,
    /// The window is layered but should be managed anyway.
    Layered,
    /// The window's border overflows its rectangle.
    BorderOverflow,
    /// The application needs an extra beat before its window is ready.
    SlowApplication,
    /// The window must never be made transparent.
    TransparencyIgnore,
}

/// Either shape of `applications.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(
    untagged,
    expecting = "expected an object of applications, or the older list of application entries"
)]
pub enum AppSpecificConfiguration {
    /// The current shape: a map of application name to its rule lists.
    Map(HashMap<String, ApplicationRules>),
    /// The older shape: an array of entries with an `options` list.
    Legacy(Vec<LegacyApplicationEntry>),
}

impl AppSpecificConfiguration {
    /// Folds every application into one set of rule lists.
    #[must_use]
    pub fn into_rule_sets(self) -> RuleSets {
        let mut sets = RuleSets::new();
        match self {
            Self::Map(apps) => {
                // A map has no order, so sort by name to keep the result stable.
                let mut apps: Vec<_> = apps.into_iter().collect();
                apps.sort_by(|a, b| a.0.cmp(&b.0));
                for (_, rules) in apps {
                    sets.ignore_rules.extend(rules.ignore);
                    sets.manage_rules.extend(rules.manage);
                    sets.floating_applications.extend(rules.floating);
                    sets.tray_and_multi_window_applications
                        .extend(rules.tray_and_multi_window);
                    sets.object_name_change_applications
                        .extend(rules.object_name_change);
                    sets.border_overflow_applications
                        .extend(rules.border_overflow);
                    sets.layered_whitelist.extend(rules.layered);
                    sets.transparency_ignore_rules
                        .extend(rules.transparency_ignore);
                    sets.slow_application_identifiers
                        .extend(rules.slow_application);
                }
            }
            Self::Legacy(entries) => {
                for entry in entries {
                    let rule = MatchingRule::Simple(entry.identifier);
                    if entry.options.is_empty() {
                        sets.ignore_rules.push(rule.clone());
                    }
                    for option in &entry.options {
                        let list = match option {
                            LegacyApplicationOption::Ignore => &mut sets.ignore_rules,
                            LegacyApplicationOption::ForceManage => &mut sets.manage_rules,
                            LegacyApplicationOption::Float => &mut sets.floating_applications,
                            LegacyApplicationOption::ObjectNameChange => {
                                &mut sets.object_name_change_applications
                            }
                            LegacyApplicationOption::TrayAndMultiWindow => {
                                &mut sets.tray_and_multi_window_applications
                            }
                            LegacyApplicationOption::Layered => &mut sets.layered_whitelist,
                            LegacyApplicationOption::BorderOverflow => {
                                &mut sets.border_overflow_applications
                            }
                            LegacyApplicationOption::SlowApplication => {
                                &mut sets.slow_application_identifiers
                            }
                            LegacyApplicationOption::TransparencyIgnore => {
                                &mut sets.transparency_ignore_rules
                            }
                        };
                        list.push(rule.clone());
                    }
                    sets.floating_applications.extend(
                        entry
                            .float_identifiers
                            .into_iter()
                            .map(MatchingRule::Simple),
                    );
                }
            }
        }
        sets
    }
}

/// The keys one application may use in the current `applications.json`.
///
/// The same lists have longer names in `mochi.json`, and writing a config name
/// here is the mistake [`load_app_specific_configuration_reporting_unknown_keys`]
/// exists to catch. Every config spelling starts with its app file spelling,
/// which is what the suggestion below is built on.
const APPLICATION_RULE_KEYS: [&str; 9] = [
    "ignore",
    "manage",
    "floating",
    "tray_and_multi_window",
    "object_name_change",
    "border_overflow",
    "layered",
    "transparency_ignore",
    "slow_application",
];

/// Parses an `applications.json` in either shape into rule lists.
///
/// The `$schema` key and any other unknown top level key is skipped. Use
/// [`load_app_specific_configuration_reporting_unknown_keys`] to hear about
/// what was skipped.
///
/// # Errors
///
/// Returns [`Error::Json`] when the document is not valid JSON or does not
/// match either shape.
pub fn load_app_specific_configuration(json: &str) -> Result<RuleSets> {
    load_app_specific_configuration_reporting_unknown_keys(json).map(|(sets, _)| sets)
}

/// [`load_app_specific_configuration`] plus a line about every key that was
/// skipped instead of being turned into rules.
///
/// A mistyped list name, `floating_applications` where the app file wants
/// `floating`, parses into no rules at all because every list defaults to
/// empty. That is not worth refusing the whole file over, but the user has to
/// hear about it, so it comes back as a message rather than an error.
///
/// # Errors
///
/// Returns [`Error::Json`] when the document is not valid JSON or does not
/// match either shape.
pub fn load_app_specific_configuration_reporting_unknown_keys(
    json: &str,
) -> Result<(RuleSets, Vec<String>)> {
    // A byte order mark in front, as a Windows editor saves it, is not JSON.
    let json = json.strip_prefix('\u{feff}').unwrap_or(json);
    let value: serde_json::Value = serde_json::from_str(json).map_err(|e| Error::json(json, &e))?;
    // A file of neither shape is wrong as a whole, so its error names where the file starts.
    let one_shape = value.is_object()
        || value
            .as_array()
            .is_some_and(|entries| entries.iter().any(serde_json::Value::is_object));
    if !one_shape && let Err(error) = AppSpecificConfiguration::deserialize(&value) {
        return Err(Error::wrong_document(
            json,
            &crate::error::json_words(&error),
        ));
    }
    let mut warnings = Vec::new();
    let value = match value {
        serde_json::Value::Object(mut map) => {
            for (app, rules) in &map {
                if app.starts_with('$') {
                    continue;
                }
                let Some(rules) = rules.as_object() else {
                    warnings.push(format!(
                        "{app:?} is not a set of rule lists, it was skipped"
                    ));
                    continue;
                };
                warnings.extend(
                    rules
                        .keys()
                        .filter(|key| !APPLICATION_RULE_KEYS.contains(&key.as_str()))
                        .map(|key| unknown_key_warning(app, key)),
                );
            }
            map.retain(|key, value| !key.starts_with('$') && value.is_object());
            serde_json::Value::Object(map)
        }
        other => other,
    };
    // A file of either shape is read as that shape, so a wrong rule in it is named as itself.
    let parsed = match value {
        serde_json::Value::Object(_) => AppSpecificConfiguration::Map(
            serde_json::from_value(value)
                .map_err(|plain| placed::<PlacedApplications>(json, plain))?,
        ),
        serde_json::Value::Array(ref entries)
            if entries.iter().any(serde_json::Value::is_object) =>
        {
            AppSpecificConfiguration::Legacy(
                serde_json::from_value(value)
                    .map_err(|plain| placed::<Vec<LegacyApplicationEntry>>(json, plain))?,
            )
        }
        other => serde_json::from_value(other)?,
    };
    Ok((parsed.into_rule_sets(), warnings))
}

/// The mistake that refused a file, read again from its text: only that read knows the line.
fn placed<'de, T: Deserialize<'de>>(json: &'de str, plain: serde_json::Error) -> Error {
    match serde_json::from_str::<T>(json) {
        Err(error) => Error::json(json, &error),
        Ok(_) => plain.into(),
    }
}

/// The current shape read from text for its mistakes alone, skipping what the loader skips.
struct PlacedApplications;

impl<'de> Deserialize<'de> for PlacedApplications {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct Applications;

        impl<'de> serde::de::Visitor<'de> for Applications {
            type Value = PlacedApplications;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object of applications")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<PlacedApplications, A::Error> {
                while let Some(app) = map.next_key::<String>()? {
                    if app.starts_with('$') {
                        map.next_value::<serde::de::IgnoredAny>()?;
                    } else {
                        map.next_value::<PlacedRules>()?;
                    }
                }
                Ok(PlacedApplications)
            }
        }

        deserializer.deserialize_map(Applications)
    }
}

/// One application's value: its rule lists when it is an object, skipped when it is not.
struct PlacedRules;

impl<'de> Deserialize<'de> for PlacedRules {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct Rules;

        impl<'de> serde::de::Visitor<'de> for Rules {
            type Value = PlacedRules;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any value")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<PlacedRules, A::Error> {
                ApplicationRules::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(|_| PlacedRules)
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<PlacedRules, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(PlacedRules)
            }

            fn visit_bool<E>(self, _: bool) -> std::result::Result<PlacedRules, E> {
                Ok(PlacedRules)
            }

            fn visit_i64<E>(self, _: i64) -> std::result::Result<PlacedRules, E> {
                Ok(PlacedRules)
            }

            fn visit_u64<E>(self, _: u64) -> std::result::Result<PlacedRules, E> {
                Ok(PlacedRules)
            }

            fn visit_f64<E>(self, _: f64) -> std::result::Result<PlacedRules, E> {
                Ok(PlacedRules)
            }

            fn visit_str<E>(self, _: &str) -> std::result::Result<PlacedRules, E> {
                Ok(PlacedRules)
            }

            fn visit_unit<E>(self) -> std::result::Result<PlacedRules, E> {
                Ok(PlacedRules)
            }
        }

        deserializer.deserialize_any(Rules)
    }
}

fn unknown_key_warning(app: &str, key: &str) -> String {
    APPLICATION_RULE_KEYS
        .iter()
        .find(|known| key.starts_with(*known))
        .map_or_else(
            || format!("{app:?} has no list called {key:?}, the rules in it were skipped"),
            |known| {
                format!(
                    "{app:?} has no list called {key:?}, did you mean {known:?}? \
                     The rules in it were skipped"
                )
            },
        )
}

// ---------------------------------------------------------------------------
// regex cache
// ---------------------------------------------------------------------------

fn regex_cache() -> &'static RwLock<HashMap<String, Arc<regex::Regex>>> {
    static CACHE: std::sync::OnceLock<RwLock<HashMap<String, Arc<regex::Regex>>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Compiles a pattern, reusing the process-wide cache.
///
/// Returns `None` for a pattern that does not compile. Only patterns that do
/// compile are cached: memoising a failure would keep a broken pattern in the
/// cache for the life of the process, so the same failure could never be
/// reported again after a config reload. A poisoned cache lock falls back to
/// compiling on the spot rather than panicking.
fn compile(pattern: &str) -> Option<Arc<regex::Regex>> {
    if let Ok(cache) = regex_cache().read()
        && let Some(hit) = cache.get(pattern)
    {
        return Some(Arc::clone(hit));
    }
    let compiled = Arc::new(regex::Regex::new(pattern).ok()?);
    if let Ok(mut cache) = regex_cache().write() {
        cache.insert(pattern.to_string(), Arc::clone(&compiled));
    }
    Some(compiled)
}

fn regex_matches(pattern: &str, value: &str) -> bool {
    compile(pattern).is_some_and(|re| re.is_match(value))
}

/// True for the identifiers whose empty value means "could not be read".
///
/// See [`crate::rules::MatchingRule::matches`]: the daemon fills these from the
/// owning process, and an empty one is the failure of that read rather than a
/// value a rule may reason about.
const fn unknowable_when_empty(kind: ApplicationIdentifier) -> bool {
    matches!(
        kind,
        ApplicationIdentifier::Exe | ApplicationIdentifier::Path
    )
}

/// `true` for the identifiers Windows itself compares case insensitively.
///
/// File names and paths are case insensitive on Windows, so a rule that writes
/// `chat.exe` has to find `Chat.exe`. A window class and a window title
/// are content rather than file names: a class is reported verbatim by the
/// platform layer and community rule files spell it exactly, and a title is
/// text the user matches deliberately, so both stay byte exact.
const fn folds_case(kind: ApplicationIdentifier) -> bool {
    matches!(
        kind,
        ApplicationIdentifier::Exe | ApplicationIdentifier::Path
    )
}

/// Lower cases `value` when the comparison folds case, and borrows it otherwise.
fn fold_case(value: &str, fold: bool) -> Cow<'_, str> {
    if fold {
        // Per character, so a sigma lowers the same at the end of a word as inside it,
        // and a final sigma as σ, as the case-insensitive regex treats it.
        Cow::Owned(
            value
                .chars()
                .flat_map(char::to_lowercase)
                .map(|c| if c == 'ς' { 'σ' } else { c })
                .collect(),
        )
    } else {
        Cow::Borrowed(value)
    }
}

/// `true` when the string carries regular expression syntax.
fn looks_like_regex(id: &str) -> bool {
    id.contains([
        '.', '*', '+', '?', '[', ']', '(', ')', '{', '}', '^', '$', '|', '\\',
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code() -> WindowInfo<'static> {
        WindowInfo::new(
            "README.md - Mochi - Editor",
            "Chrome_WidgetWin_1",
            "Editor.exe",
            r"C:\Users\someone\AppData\Local\Programs\Editor\Editor.exe",
        )
    }

    #[test]
    fn every_strategy_behaves() {
        let w = code();
        let rule =
            |strategy, id: &str| IdWithIdentifier::new(ApplicationIdentifier::Exe, id, strategy);

        assert!(rule(MatchingStrategy::Equals, "Editor.exe").matches(&w));
        // Changed behaviour: an Exe is a file name, so its case does not count.
        assert!(rule(MatchingStrategy::Equals, "editor.exe").matches(&w));
        assert!(rule(MatchingStrategy::DoesNotEqual, "notepad.exe").matches(&w));
        assert!(rule(MatchingStrategy::StartsWith, "Edit").matches(&w));
        assert!(rule(MatchingStrategy::DoesNotStartWith, "Vs").matches(&w));
        assert!(rule(MatchingStrategy::EndsWith, ".exe").matches(&w));
        assert!(rule(MatchingStrategy::DoesNotEndWith, ".dll").matches(&w));
        assert!(rule(MatchingStrategy::Contains, "dit").matches(&w));
        assert!(rule(MatchingStrategy::DoesNotContain, "browser").matches(&w));
        assert!(rule(MatchingStrategy::Regex, "^Editor\\.exe$").matches(&w));
        assert!(!rule(MatchingStrategy::Regex, "^browser").matches(&w));
    }

    #[test]
    fn legacy_is_equals_for_a_plain_identifier() {
        let w = WindowInfo::new("", "SoundPlugClass", "", "");
        let plain = IdWithIdentifier::new(
            ApplicationIdentifier::Class,
            "SoundPlugClass",
            MatchingStrategy::Legacy,
        );
        assert!(plain.matches(&w));

        let partial = IdWithIdentifier::new(
            ApplicationIdentifier::Class,
            "Sound",
            MatchingStrategy::Legacy,
        );
        assert!(
            !partial.matches(&w),
            "a plain legacy id is not a substring match"
        );
    }

    #[test]
    fn legacy_falls_back_to_regex_when_the_id_looks_like_one() {
        let w = WindowInfo::new("Picture in Picture", "", "", "");
        let re = IdWithIdentifier::new(
            ApplicationIdentifier::Title,
            "[Pp]icture.in.[Pp]icture",
            MatchingStrategy::Legacy,
        );
        assert!(re.matches(&w));
        let dots = IdWithIdentifier::new(
            ApplicationIdentifier::Title,
            "Picture.in.Picture",
            MatchingStrategy::Legacy,
        );
        assert!(dots.matches(&w));
    }

    #[test]
    fn a_missing_strategy_is_legacy() {
        let rule: IdWithIdentifier =
            serde_json::from_str(r#"{"kind":"Exe","id":"a.exe"}"#).unwrap();
        assert_eq!(rule.strategy(), MatchingStrategy::Legacy);
        assert!(rule.matches(&WindowInfo::new("", "", "a.exe", "")));
    }

    #[test]
    fn a_broken_regex_never_matches_and_is_reported() {
        let broken = IdWithIdentifier::new(
            ApplicationIdentifier::Title,
            "([unclosed",
            MatchingStrategy::Regex,
        );
        assert!(!broken.matches(&code()));
        assert!(matches!(broken.validate(), Err(Error::InvalidRegex { .. })));
        let good = IdWithIdentifier::new(
            ApplicationIdentifier::Title,
            "^ok$",
            MatchingStrategy::Regex,
        );
        assert!(good.validate().is_ok());
    }

    #[test]
    fn composite_rules_need_every_condition() {
        let studio = MatchingRule::Composite(vec![
            IdWithIdentifier::new(
                ApplicationIdentifier::Class,
                "Sound Studio Window Class",
                MatchingStrategy::Equals,
            ),
            IdWithIdentifier::new(
                ApplicationIdentifier::Title,
                "Sound",
                MatchingStrategy::DoesNotContain,
            ),
        ]);
        assert!(studio.matches(&WindowInfo::new(
            "Plugin",
            "Sound Studio Window Class",
            "",
            ""
        )));
        assert!(!studio.matches(&WindowInfo::new(
            "Sound Studio 12",
            "Sound Studio Window Class",
            "",
            ""
        )));
        assert!(!studio.matches(&WindowInfo::new("Plugin", "Other", "", "")));
        assert_eq!(studio.conditions().len(), 2);
        assert!(!MatchingRule::Composite(vec![]).matches(&code()));
    }

    #[test]
    fn composite_rules_deserialise_from_a_nested_array() {
        let json = r#"[
            {"kind":"Class","id":"A","matching_strategy":"Equals"},
            {"kind":"Title","id":"B","matching_strategy":"DoesNotContain"}
        ]"#;
        let rule: MatchingRule = serde_json::from_str(json).unwrap();
        assert!(matches!(rule, MatchingRule::Composite(ref v) if v.len() == 2));
    }

    #[test]
    fn the_users_ignore_rules_deserialise_verbatim() {
        let json = r#"[
            { "kind": "Path", "id": "games\\common", "matching_strategy": "Contains" },
            { "kind": "Exe", "id": "backdrop64.exe", "matching_strategy": "Equals" },
            { "kind": "Title", "id": "[Pp]icture.in.[Pp]icture", "matching_strategy": "Regex" },
            { "kind": "Title", "id": " - Viewer", "matching_strategy": "EndsWith" }
        ]"#;
        let rules: Vec<MatchingRule> = serde_json::from_str(json).unwrap();
        assert_eq!(rules.len(), 4);

        let game = WindowInfo::new("Game", "", "game.exe", r"D:\games\common\Game\game.exe");
        assert!(matches_any(&rules, &game));

        let pip = WindowInfo::new("Picture-in-Picture", "", "browser.exe", "");
        assert!(matches_any(&rules, &pip));

        let viewer = WindowInfo::new("image.png - Viewer", "", "Viewer.exe", "");
        assert!(matches_any(&rules, &viewer));

        assert!(!matches_any(&rules, &code()));
        assert!(rules.iter().all(|r| r.validate().is_ok()));
    }

    #[test]
    fn rule_sets_decide_in_priority_order() {
        let mut sets = RuleSets::new();
        sets.ignore_rules.push(MatchingRule::simple(
            ApplicationIdentifier::Exe,
            "bar.exe",
            MatchingStrategy::Equals,
        ));
        sets.floating_applications.push(MatchingRule::simple(
            ApplicationIdentifier::Exe,
            "Calculator.exe",
            MatchingStrategy::Equals,
        ));

        let bar = WindowInfo::new("", "", "bar.exe", "");
        let calc = WindowInfo::new("", "", "Calculator.exe", "");
        assert_eq!(sets.decide(&bar), RuleDecision::Ignore);
        assert_eq!(sets.decide(&calc), RuleDecision::Float);
        assert_eq!(sets.decide(&code()), RuleDecision::Tile);
        assert!(sets.should_ignore(&bar));
        assert!(sets.should_float(&calc));
        assert!(!sets.is_empty());
        assert_eq!(sets.len(), 2);
    }

    #[test]
    fn ignore_wins_over_float() {
        let mut sets = RuleSets::new();
        let rule = MatchingRule::simple(
            ApplicationIdentifier::Exe,
            "a.exe",
            MatchingStrategy::Equals,
        );
        sets.ignore_rules.push(rule.clone());
        sets.floating_applications.push(rule);
        assert_eq!(
            sets.decide(&WindowInfo::new("", "", "a.exe", "")),
            RuleDecision::Ignore
        );
    }

    #[test]
    fn every_predicate_reads_its_own_list() {
        let rule = MatchingRule::simple(
            ApplicationIdentifier::Exe,
            "a.exe",
            MatchingStrategy::Equals,
        );
        let w = WindowInfo::new("", "", "a.exe", "");
        let mut sets = RuleSets::new();
        sets.manage_rules.push(rule.clone());
        sets.tray_and_multi_window_applications.push(rule.clone());
        sets.object_name_change_applications.push(rule.clone());
        sets.border_overflow_applications.push(rule.clone());
        sets.layered_whitelist.push(rule.clone());
        sets.transparency_ignore_rules.push(rule.clone());
        sets.slow_application_identifiers.push(rule);
        assert!(sets.should_manage(&w));
        assert!(sets.is_tray_or_multi_window(&w));
        assert!(sets.changes_object_name(&w));
        assert!(sets.is_slow(&w));
        assert_eq!(sets.len(), 7);
    }

    #[test]
    fn rule_sets_extend_and_validate() {
        let mut a = RuleSets::new();
        a.ignore_rules.push(MatchingRule::simple(
            ApplicationIdentifier::Exe,
            "a.exe",
            MatchingStrategy::Equals,
        ));
        let mut b = RuleSets::new();
        b.ignore_rules.push(MatchingRule::simple(
            ApplicationIdentifier::Title,
            "([",
            MatchingStrategy::Regex,
        ));
        a.extend(b);
        assert_eq!(a.ignore_rules.len(), 2);
        assert_eq!(a.validate().len(), 1);
        assert!(RuleSets::new().is_empty());
    }

    #[test]
    fn loads_the_current_applications_json_shape() {
        let json = r#"{
            "$schema": "https://example.invalid/schema.json",
            "Vault": {
                "ignore": [{ "kind": "Exe", "id": "Vault.exe", "matching_strategy": "Equals" }]
            },
            "Sound Studio": {
                "ignore": [
                    { "kind": "Class", "id": "AudioPlugWindow", "matching_strategy": "Legacy" },
                    [
                        { "kind": "Class", "id": "Sound Studio Window Class", "matching_strategy": "Equals" },
                        { "kind": "Title", "id": "Sound", "matching_strategy": "DoesNotContain" }
                    ]
                ]
            },
            "Builder": {
                "object_name_change": [{ "kind": "Exe", "id": "builder64.exe", "matching_strategy": "Equals" }]
            },
            "Vector Suite 2": {
                "ignore": [{ "kind": "Exe", "id": "Vector.exe", "matching_strategy": "Equals" }],
                "manage": [{ "kind": "Title", "id": "Vector Suite 2", "matching_strategy": "Equals" }]
            },
            "Chat": {
                "tray_and_multi_window": [{ "kind": "Exe", "id": "Chat.exe", "matching_strategy": "Equals" }],
                "layered": [{ "kind": "Exe", "id": "Chat.exe", "matching_strategy": "Equals" }],
                "slow_application": [{ "kind": "Exe", "id": "Chat.exe", "matching_strategy": "Equals" }],
                "transparency_ignore": [{ "kind": "Exe", "id": "Chat.exe", "matching_strategy": "Equals" }],
                "floating": [{ "kind": "Title", "id": "Chat Updater", "matching_strategy": "Equals" }],
                "border_overflow": [{ "kind": "Exe", "id": "Chat.exe", "matching_strategy": "Equals" }]
            }
        }"#;
        let sets = load_app_specific_configuration(json).unwrap();
        assert_eq!(sets.ignore_rules.len(), 4);
        assert_eq!(sets.manage_rules.len(), 1);
        assert_eq!(sets.object_name_change_applications.len(), 1);
        assert_eq!(sets.tray_and_multi_window_applications.len(), 1);
        assert_eq!(sets.layered_whitelist.len(), 1);
        assert_eq!(sets.slow_application_identifiers.len(), 1);
        assert_eq!(sets.transparency_ignore_rules.len(), 1);
        assert_eq!(sets.floating_applications.len(), 1);
        assert_eq!(sets.border_overflow_applications.len(), 1);

        assert!(sets.should_ignore(&WindowInfo::new("", "", "Vault.exe", "")));
        assert!(sets.should_ignore(&WindowInfo::new(
            "Plugin",
            "Sound Studio Window Class",
            "",
            ""
        )));
        assert!(!sets.should_ignore(&WindowInfo::new(
            "Sound Studio 12",
            "Sound Studio Window Class",
            "",
            ""
        )));
        assert!(sets.changes_object_name(&WindowInfo::new("", "", "builder64.exe", "")));
    }

    #[test]
    fn loads_the_legacy_applications_json_shape() {
        let json = r#"[
            {
                "name": "Browser",
                "identifier": { "kind": "Exe", "id": "browser.exe", "matching_strategy": "Equals" },
                "options": ["object_name_change", "tray_and_multi_window"]
            },
            {
                "name": "Old Ignored App",
                "identifier": { "kind": "Exe", "id": "old.exe", "matching_strategy": "Equals" }
            },
            {
                "name": "Forced",
                "identifier": { "kind": "Exe", "id": "forced.exe", "matching_strategy": "Equals" },
                "options": ["force_manage", "layered", "border_overflow", "slow_application", "transparency_ignore", "float", "ignore"],
                "float_identifiers": [{ "kind": "Title", "id": "Settings", "matching_strategy": "Equals" }]
            }
        ]"#;
        let sets = load_app_specific_configuration(json).unwrap();
        assert_eq!(sets.object_name_change_applications.len(), 1);
        assert_eq!(sets.tray_and_multi_window_applications.len(), 1);
        assert_eq!(sets.manage_rules.len(), 1);
        assert_eq!(sets.layered_whitelist.len(), 1);
        assert_eq!(sets.border_overflow_applications.len(), 1);
        assert_eq!(sets.slow_application_identifiers.len(), 1);
        assert_eq!(sets.transparency_ignore_rules.len(), 1);
        assert_eq!(sets.floating_applications.len(), 2);
        assert_eq!(
            sets.ignore_rules.len(),
            2,
            "one entry without options plus one explicit ignore"
        );
    }

    #[test]
    fn a_broken_applications_json_is_an_error() {
        assert!(load_app_specific_configuration("not json").is_err());
        assert!(load_app_specific_configuration(r#"{"App": 5}"#).is_ok());
    }

    #[test]
    fn a_string_left_open_in_an_applications_json_is_placed_on_its_line() {
        let error = load_app_specific_configuration("{\n  \"App\": \"x\n}\n")
            .unwrap_err()
            .to_string();
        assert!(error.ends_with(" at line 2 column 12"), "{error}");
    }

    #[test]
    fn an_applications_json_of_the_wrong_shape_is_named_without_the_rust_type() {
        for text in ["5", "\"x\"", "true", "null", "[5, 6]", "[\"x\"]"] {
            let error = load_app_specific_configuration(text)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("expected an object of applications"),
                "{text}: {error}"
            );
            assert!(
                !error.contains("AppSpecificConfiguration"),
                "{text}: {error}"
            );
            assert!(!error.contains("untagged"), "{text}: {error}");
        }
    }

    #[test]
    fn a_wrong_rule_in_an_applications_json_of_either_shape_is_named() {
        for (text, words) in [
            (
                r#"{"Example": {"floating": [5]}}"#,
                "expected a rule object with a kind and an id",
            ),
            (r#"{"Example": {"floating": "x"}}"#, "expected a list"),
            (r#"[{"identifier": 5}]"#, "expected an object"),
            (r#"[{"name": "x"}]"#, "missing field `identifier`"),
            (
                r#"[{"identifier": {"kind": "Exe", "id": "a.exe", "matching_strategy": "Equals"}, "options": ["nope"]}]"#,
                "unknown variant `nope`",
            ),
            (
                r#"[{"identifier": {"kind": "Exe", "id": "a.exe", "matching_strategy": "Equals"}}, 5]"#,
                "invalid type: integer `5`, expected an object",
            ),
        ] {
            let error = load_app_specific_configuration(text)
                .unwrap_err()
                .to_string();
            assert!(error.contains(words), "{text}: {error}");
            assert!(
                !error.contains("expected an object of applications"),
                "{text}: {error}"
            );
            for rust in ["IdWithIdentifier", "LegacyApplicationEntry", "struct"] {
                assert!(!error.contains(rust), "{text}: {error}");
            }
        }
    }

    #[test]
    fn rule_sets_round_trip_through_json() {
        let json = r#"{
            "ignore_rules": [{ "kind": "Exe", "id": "a.exe", "matching_strategy": "Equals" }],
            "floating_applications": [
                [
                    { "kind": "Exe", "id": "b.exe", "matching_strategy": "Equals" },
                    { "kind": "Title", "id": "Options", "matching_strategy": "StartsWith" }
                ]
            ]
        }"#;
        let sets: RuleSets = serde_json::from_str(json).unwrap();
        assert_eq!(sets.ignore_rules.len(), 1);
        assert_eq!(sets.floating_applications.len(), 1);

        let round = serde_json::to_string(&sets).unwrap();
        assert_eq!(serde_json::from_str::<RuleSets>(&round).unwrap(), sets);
    }

    // -----------------------------------------------------------------
    // regressions
    // -----------------------------------------------------------------

    /// Six community rule entries that pair a broad `ignore` with a narrow
    /// `manage`, each with the shape of the entry that once lost its window.
    const RESCUED: &str = r#"{
        "Vector Suite 2": {
            "ignore": [{ "kind": "Exe", "id": "Vector.exe", "matching_strategy": "Equals" }],
            "manage": [{ "kind": "Title", "id": "Vector Suite 2", "matching_strategy": "Equals" }]
        },
        "Raster Suite 2": {
            "ignore": [{ "kind": "Exe", "id": "Raster.exe", "matching_strategy": "Equals" }],
            "manage": [{ "kind": "Title", "id": "Raster Suite 2", "matching_strategy": "Equals" }]
        },
        "Layout Suite 2": {
            "ignore": [{ "kind": "Exe", "id": "Layout.exe", "matching_strategy": "Equals" }],
            "manage": [{ "kind": "Title", "id": "Layout Suite 2", "matching_strategy": "Equals" }]
        },
        "Game Hub": {
            "ignore": [{ "kind": "Class", "id": "Chrome_RenderWidgetHostHWND", "matching_strategy": "Legacy" }],
            "manage": [{ "kind": "Exe", "id": "HubClient.exe", "matching_strategy": "Equals" }],
            "tray_and_multi_window": [{ "kind": "Exe", "id": "HubClient.exe", "matching_strategy": "Equals" }]
        },
        "diagram": {
            "ignore": [
                { "kind": "Class", "id": "DIAGRAMS", "matching_strategy": "Equals" },
                { "kind": "Class", "id": "DIAGRAMQ", "matching_strategy": "Equals" }
            ],
            "manage": [{ "kind": "Class", "id": "DIAGRAMA", "matching_strategy": "Equals" }]
        },
        "Messenger": {
            "ignore": [
                { "kind": "Class", "id": "MessengerLoginWndForPC", "matching_strategy": "Equals" },
                { "kind": "Class", "id": "ChatWnd", "matching_strategy": "Equals" },
                { "kind": "Exe", "id": "MessengerAppEx.exe", "matching_strategy": "Equals" }
            ],
            "manage": [{ "kind": "Class", "id": "MessengerMainWndForPC", "matching_strategy": "Equals" }],
            "tray_and_multi_window": [{ "kind": "Class", "id": "MessengerMainWndForPC", "matching_strategy": "Equals" }]
        }
    }"#;

    /// One representative main window per rescued application.
    fn rescued_main_windows() -> Vec<(&'static str, WindowInfo<'static>)> {
        vec![
            (
                "Vector Suite 2",
                WindowInfo::new(
                    "Vector Suite 2",
                    "Qt5152QWindowIcon",
                    "Vector.exe",
                    r"C:\Program Files\Suite\Vector 2\Vector.exe",
                ),
            ),
            (
                "Raster Suite 2",
                WindowInfo::new(
                    "Raster Suite 2",
                    "Qt5152QWindowIcon",
                    "Raster.exe",
                    r"C:\Program Files\Suite\Raster 2\Raster.exe",
                ),
            ),
            (
                "Layout Suite 2",
                WindowInfo::new(
                    "Layout Suite 2",
                    "Qt5152QWindowIcon",
                    "Layout.exe",
                    r"C:\Program Files\Suite\Layout 2\Layout.exe",
                ),
            ),
            (
                "Game Hub",
                WindowInfo::new(
                    "GAME HUB",
                    "Chrome_RenderWidgetHostHWND",
                    "HubClient.exe",
                    r"C:\Program Files (x86)\Game Hub\HubClient.exe",
                ),
            ),
            (
                "diagram",
                WindowInfo::new(
                    "Drawing1 - Diagram",
                    "DIAGRAMA",
                    "DIAGRAM.EXE",
                    r"C:\Program Files\Office Suite\root\App16\DIAGRAM.EXE",
                ),
            ),
            (
                "Messenger",
                WindowInfo::new(
                    "Messenger",
                    "MessengerMainWndForPC",
                    "Messenger.exe",
                    r"C:\Program Files\Messenger\Messenger.exe",
                ),
            ),
        ]
    }

    #[test]
    fn an_ignore_rule_the_user_wrote_themselves_cannot_be_overruled() {
        // A community rule file is written for everybody and uses a broad
        // ignore with a narrow manage to rescue an application's main window.
        // That is why a manage rule beats an ignore rule at all. It must not
        // also let a stranger's file cancel the line the user wrote to keep a
        // game off the tiling grid.
        let game = WindowInfo {
            exe: "Voyage.exe",
            class: "EngineWndClass",
            title: "Voyage: Far Shore",
            path: r"C:\Games\Voyage\Voyage.exe",
        };

        let community = MatchingRule::simple(
            ApplicationIdentifier::Exe,
            "Voyage.exe".to_owned(),
            MatchingStrategy::Equals,
        );

        // Only the community file says anything: its manage rule rescues the
        // window from its own ignore rule, which is the idiom working.
        let mut rules = RuleSets::new();
        rules.ignore_rules.push(MatchingRule::simple(
            ApplicationIdentifier::Class,
            "EngineWndClass".to_owned(),
            MatchingStrategy::Equals,
        ));
        rules.manage_rules.push(community.clone());
        assert_eq!(rules.decide(&game), RuleDecision::Tile);

        // Now the user has written the same ignore in their own file. Their
        // line is the last word, whatever the community file wants.
        rules.own_ignore_rules.push(MatchingRule::simple(
            ApplicationIdentifier::Path,
            r"C:\Games".to_owned(),
            MatchingStrategy::StartsWith,
        ));
        assert_eq!(
            rules.decide(&game),
            RuleDecision::Ignore,
            "a rule file the user merely pointed at overruled the one they wrote themselves"
        );
    }

    #[test]
    fn a_narrow_manage_rule_rescues_a_window_from_a_broad_ignore_rule() {
        let sets = load_app_specific_configuration(RESCUED).unwrap();
        for (name, window) in rescued_main_windows() {
            assert!(
                sets.should_manage(&window),
                "{name}: the manage rule should name this window"
            );
            assert_ne!(
                sets.decide(&window),
                RuleDecision::Ignore,
                "{name}: a manage rule has to beat the broad ignore rule"
            );
        }
    }

    #[test]
    fn a_legacy_id_with_literal_parentheses_matches_the_real_window_class() {
        let lookup = IdWithIdentifier::new(
            ApplicationIdentifier::Class,
            "LOOKUP_(1.5a)",
            MatchingStrategy::Legacy,
        );
        assert!(
            lookup.matches(&WindowInfo::new("Lookup", "LOOKUP_(1.5a)", "", "")),
            "the real class, with the parentheses in it"
        );
        assert!(
            !lookup.matches(&WindowInfo::new("Lookup", "LOOKUP_", "", "")),
            "and not every class that starts like it"
        );

        let android = IdWithIdentifier::new(
            ApplicationIdentifier::Class,
            "android(splash)",
            MatchingStrategy::Legacy,
        );
        assert!(android.matches(&WindowInfo::new("", "android(splash)", "", "")));

        // A legacy id stays ambiguous on purpose: `LOOKUP_(1.5a)` read as a
        // regular expression also matches `LOOKUP_1x5a`, and a rule file
        // that meant the pattern keeps working. No such class exists; the class
        // that does exist is the one that used to be missed.
        assert!(lookup.matches(&WindowInfo::new("", "LOOKUP_1x5a", "", "")));
    }

    #[test]
    fn a_legacy_id_is_never_a_substring_match() {
        let rule = IdWithIdentifier::new(
            ApplicationIdentifier::Exe,
            "a.exe",
            MatchingStrategy::Legacy,
        );
        assert!(rule.matches(&WindowInfo::new("", "", "a.exe", "")));
        assert!(
            !rule.matches(&WindowInfo::new("", "", "extra.exec", "")),
            "a legacy id describes the whole value, not a part of it"
        );
    }

    #[test]
    fn an_empty_id_matches_no_window_and_is_reported() {
        for strategy in [
            MatchingStrategy::Legacy,
            MatchingStrategy::Equals,
            MatchingStrategy::StartsWith,
            MatchingStrategy::EndsWith,
            MatchingStrategy::Contains,
            MatchingStrategy::Regex,
            MatchingStrategy::DoesNotEqual,
            MatchingStrategy::DoesNotContain,
        ] {
            let rule = IdWithIdentifier::new(ApplicationIdentifier::Exe, "", strategy);
            assert!(
                !rule.matches(&code()),
                "{strategy:?} with an empty id must not match"
            );
            assert!(
                rule.validate().is_err(),
                "{strategy:?} with an empty id must be reported"
            );
        }

        let mut sets = RuleSets::new();
        sets.ignore_rules.push(MatchingRule::simple(
            ApplicationIdentifier::Title,
            "",
            MatchingStrategy::Contains,
        ));
        assert_eq!(
            sets.decide(&code()),
            RuleDecision::Tile,
            "an empty ignore rule must not disable the window manager"
        );
        assert_eq!(sets.validate().len(), 1);
    }

    #[test]
    fn a_path_rule_takes_either_slash() {
        let w = WindowInfo::new("", "", "game.exe", r"C:\Games\Big\game.exe");
        let hit = |id: &str, strategy| {
            IdWithIdentifier::new(ApplicationIdentifier::Path, id, strategy).matches(&w)
        };
        for (id, strategy) in [
            ("C:/Games/Big/game.exe", MatchingStrategy::Equals),
            ("C:/Games/Big/game.exe", MatchingStrategy::Legacy),
            ("c:/games/", MatchingStrategy::StartsWith),
            ("/Big/", MatchingStrategy::Contains),
        ] {
            assert!(hit(id, strategy), "{strategy:?} missed {id}");
        }
        assert!(!hit("C:/Games/", MatchingStrategy::DoesNotStartWith));
        // A title is text, there a slash is a slash.
        let title = WindowInfo::new(r"a\b", "", "", "");
        assert!(
            !IdWithIdentifier::new(
                ApplicationIdentifier::Title,
                "a/b",
                MatchingStrategy::Equals
            )
            .matches(&title)
        );
    }

    #[test]
    fn an_exe_or_path_rule_ignores_the_case_windows_does_not_care_about() {
        let w = code();
        let exe = |id: &str, strategy| {
            IdWithIdentifier::new(ApplicationIdentifier::Exe, id, strategy).matches(&w)
        };
        assert!(exe("editor.exe", MatchingStrategy::Equals));
        assert!(exe("EDITOR.EXE", MatchingStrategy::Legacy));
        assert!(exe("editor", MatchingStrategy::StartsWith));
        assert!(exe(".EXE", MatchingStrategy::EndsWith));
        assert!(exe("DIT", MatchingStrategy::Contains));
        assert!(exe("^editor\\.exe$", MatchingStrategy::Regex));
        assert!(!exe("editor.exe", MatchingStrategy::DoesNotEqual));

        let path = |id: &str, strategy| {
            IdWithIdentifier::new(ApplicationIdentifier::Path, id, strategy).matches(&w)
        };
        assert!(path(r"c:\users\someone", MatchingStrategy::StartsWith));
        assert!(path(r"programs\editor", MatchingStrategy::Contains));

        // Class and Title stay byte exact: they are content, not file names.
        let title = IdWithIdentifier::new(
            ApplicationIdentifier::Title,
            "readme.md - mochi - editor",
            MatchingStrategy::Equals,
        );
        assert!(!title.matches(&w));
        let class = IdWithIdentifier::new(
            ApplicationIdentifier::Class,
            "chrome_widgetwin_1",
            MatchingStrategy::Equals,
        );
        assert!(!class.matches(&w));
    }

    #[test]
    fn a_rule_that_is_reported_as_dropped_is_really_dropped() {
        let mut sets = RuleSets::new();
        sets.ignore_rules.push(MatchingRule::simple(
            ApplicationIdentifier::Title,
            "([unclosed",
            MatchingStrategy::Regex,
        ));
        sets.ignore_rules.push(MatchingRule::simple(
            ApplicationIdentifier::Exe,
            "",
            MatchingStrategy::Contains,
        ));
        let keeper = MatchingRule::simple(
            ApplicationIdentifier::Exe,
            "bar.exe",
            MatchingStrategy::Equals,
        );
        sets.ignore_rules.push(keeper.clone());

        let dropped = sets.drop_invalid();
        assert_eq!(dropped.len(), 2);
        assert!(
            dropped
                .iter()
                .any(|e| matches!(e, Error::InvalidRegex { .. }))
        );
        assert!(
            dropped
                .iter()
                .any(|e| matches!(e, Error::EmptyRuleId { .. }))
        );
        assert_eq!(sets.ignore_rules, vec![keeper]);
        assert!(sets.validate().is_empty(), "nothing broken is left behind");
        assert!(sets.drop_invalid().is_empty(), "a second pass is quiet");
    }

    #[test]
    fn a_mistyped_list_name_is_reported_instead_of_being_dropped_in_silence() {
        let json = r#"{
            "$schema": "https://example.invalid/schema.json",
            "Calculator": {
                "floating_applications": [{ "kind": "Exe", "id": "Calculator.exe", "matching_strategy": "Equals" }]
            },
            "Launcher": {
                "ignore": [{ "kind": "Exe", "id": "launcher.exe", "matching_strategy": "Equals" }]
            },
            "Nonsense": 5
        }"#;
        let (sets, warnings) =
            load_app_specific_configuration_reporting_unknown_keys(json).unwrap();
        assert_eq!(sets.floating_applications.len(), 0);
        assert_eq!(sets.ignore_rules.len(), 1, "the good app still loads");
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("floating_applications")
                    && w.contains("did you mean \"floating\"")),
            "{warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("Nonsense")),
            "{warnings:?}"
        );
        assert!(load_app_specific_configuration(json).is_ok(), "not fatal");
    }

    #[test]
    fn app_rules_saved_with_a_byte_order_mark_load() {
        let json = "\u{feff}{\"Launcher\": {\"ignore\": \
                    [{\"kind\": \"Exe\", \"id\": \"launcher.exe\", \"matching_strategy\": \"Equals\"}]}}";
        let (sets, warnings) =
            load_app_specific_configuration_reporting_unknown_keys(json).unwrap();
        assert_eq!(sets.ignore_rules.len(), 1);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn a_pattern_that_does_not_compile_is_not_memoised_as_a_failure() {
        let pattern = "([never memoised";
        assert!(compile(pattern).is_none());
        let cached = regex_cache().read().unwrap().contains_key(pattern);
        assert!(!cached, "a compile failure must not be cached forever");
    }

    #[test]
    fn unknown_option_strings_are_a_hard_error_not_a_silent_drop() {
        let json = r#"[{
            "name": "X",
            "identifier": { "kind": "Exe", "id": "x.exe" },
            "options": ["teleport"]
        }]"#;
        assert!(load_app_specific_configuration(json).is_err());
    }

    #[test]
    fn an_identity_that_could_not_be_read_decides_nothing() {
        // `exe` and `path` come back empty when the owning process could not be
        // opened, which is what an elevated program or an anti-cheat-protected
        // game looks like from a normal-integrity process. Empty there means
        // unknown, and it used to be compared as though it were a value: every
        // negative strategy came back true, so a single negative entry in
        // `manage_rules` silently managed every such window, and the ignore
        // rule written for that very game could never fire.
        let protected = WindowInfo {
            exe: "",
            class: "EngineWndClass",
            title: "Some Game",
            path: "",
        };

        for strategy in [
            MatchingStrategy::DoesNotEqual,
            MatchingStrategy::DoesNotStartWith,
            MatchingStrategy::DoesNotEndWith,
            MatchingStrategy::DoesNotContain,
        ] {
            for kind in [ApplicationIdentifier::Exe, ApplicationIdentifier::Path] {
                let rule = MatchingRule::simple(kind, "anything.exe".to_owned(), strategy);
                assert!(
                    !rule.matches(&protected),
                    "{kind:?} {strategy:?} matched a window whose identity could not be read"
                );
            }
        }

        // A positive strategy was already false and must stay false.
        let positive = MatchingRule::simple(
            ApplicationIdentifier::Exe,
            "anything.exe".to_owned(),
            MatchingStrategy::Equals,
        );
        assert!(!positive.matches(&protected));

        // And a title that is genuinely empty is still a value a rule may
        // reason about: an untitled window really has no title.
        let untitled = WindowInfo {
            exe: "explorer.exe",
            class: "CabinetWClass",
            title: "",
            path: r"C:\Windows\explorer.exe",
        };
        let by_title = MatchingRule::simple(
            ApplicationIdentifier::Title,
            "Downloads".to_owned(),
            MatchingStrategy::DoesNotEqual,
        );
        assert!(
            by_title.matches(&untitled),
            "an empty title is a real value, not a failed read"
        );
    }
}
