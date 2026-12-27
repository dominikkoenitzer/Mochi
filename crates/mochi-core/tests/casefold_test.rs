// A path rule matches a folder whatever the case of its letters, non-ASCII ones included.
use mochi_core::rules::{ApplicationIdentifier, MatchingRule, MatchingStrategy, WindowInfo};

#[test]
fn a_path_rule_matches_a_folder_with_an_umlaut_in_any_case() {
    // Only the umlaut differs in case; ASCII letters already fold today.
    let window = WindowInfo::new(
        "Tool",
        "ToolWnd",
        "tool.exe",
        r"C:\Users\MÜLLER\Tools\tool.exe",
    );
    let rule = MatchingRule::simple(
        ApplicationIdentifier::Path,
        r"C:\Users\müller\Tools".to_owned(),
        MatchingStrategy::StartsWith,
    );
    assert!(rule.matches(&window));
}

fn path_rule(id: &str, strategy: MatchingStrategy) -> MatchingRule {
    MatchingRule::simple(ApplicationIdentifier::Path, id.to_owned(), strategy)
}

fn window_at(path: &str) -> WindowInfo<'_> {
    WindowInfo::new("Tool", "ToolWnd", "a.exe", path)
}

#[test]
fn a_sigma_folds_the_same_wherever_it_stands_in_the_word() {
    // Lowering a whole string turns a word-final capital sigma into a final sigma.
    let window = window_at(r"C:\ΟΣΤ\a.exe");
    assert!(path_rule("ΟΣ", MatchingStrategy::Regex).matches(&window));
    assert!(path_rule("ΟΣ", MatchingStrategy::Contains).matches(&window));
    assert!(path_rule(r"C:\ΟΣ", MatchingStrategy::StartsWith).matches(&window));
    assert!(!path_rule("ΟΣ", MatchingStrategy::DoesNotContain).matches(&window));
}

#[test]
fn every_path_strategy_compares_without_regard_to_case() {
    let window = window_at(r"C:\Users\MÜLLER\Tools\tool.exe");
    for (strategy, id, expected) in [
        (
            MatchingStrategy::Equals,
            r"c:\users\müller\tools\TOOL.EXE",
            true,
        ),
        (
            MatchingStrategy::DoesNotEqual,
            r"c:\users\müller\tools\TOOL.EXE",
            false,
        ),
        (MatchingStrategy::StartsWith, r"c:\users\müller", true),
        (
            MatchingStrategy::DoesNotStartWith,
            r"c:\users\müller",
            false,
        ),
        (MatchingStrategy::EndsWith, r"müller\tools\TOOL.EXE", true),
        (
            MatchingStrategy::DoesNotEndWith,
            r"müller\tools\TOOL.EXE",
            false,
        ),
        (MatchingStrategy::Contains, r"\müller\", true),
        (MatchingStrategy::DoesNotContain, r"\müller\", false),
        (MatchingStrategy::Regex, r"\\müller\\", true),
    ] {
        assert_eq!(
            path_rule(id, strategy).matches(&window),
            expected,
            "{strategy:?}"
        );
    }
}

fn exe_rule(id: &str, strategy: MatchingStrategy) -> MatchingRule {
    MatchingRule::simple(ApplicationIdentifier::Exe, id.to_owned(), strategy)
}

#[test]
fn a_final_sigma_matches_a_capital_sigma_at_the_end_of_a_word() {
    // These matched when the whole string was lowered, which turns a word-final Σ into ς.
    let lower = WindowInfo::new("Tool", "ToolWnd", "λογος", r"C:\λογος\a.exe");
    let upper = WindowInfo::new("Tool", "ToolWnd", "ΛΟΓΟΣ", r"C:\ΛΟΓΟΣ\a.exe");
    assert!(path_rule("ΛΟΓΟΣ", MatchingStrategy::Contains).matches(&lower));
    assert!(path_rule(r"λογος\", MatchingStrategy::Contains).matches(&upper));
    assert!(exe_rule("ΛΟΓΟΣ", MatchingStrategy::Equals).matches(&lower));
    assert!(!path_rule("ΛΟΓΟΣ", MatchingStrategy::DoesNotContain).matches(&lower));
}

#[test]
fn a_final_sigma_matches_a_capital_sigma_anywhere_else() {
    // Whole-string lowering missed these too: a Σ before ".exe" is not at the end of a word.
    let lower = WindowInfo::new("Tool", "ToolWnd", "λογος.exe", r"C:\λογος\a.exe");
    let upper = WindowInfo::new("Tool", "ToolWnd", "ΛΟΓΟΣ.EXE", r"C:\ΛΟΓΟΣ\a.exe");
    assert!(exe_rule("ΛΟΓΟΣ.EXE", MatchingStrategy::Equals).matches(&lower));
    assert!(exe_rule("λογος.exe", MatchingStrategy::Equals).matches(&upper));
    assert!(!exe_rule("ΛΟΓΟΣ.EXE", MatchingStrategy::DoesNotEqual).matches(&lower));
    assert!(path_rule("λογοσ", MatchingStrategy::Contains).matches(&lower));
}

#[test]
fn a_dotted_capital_i_folds_the_same_on_both_sides() {
    // İ lowers to two characters, i and a combining dot, in the rule and in the path alike.
    let window = window_at(r"C:\İZMİR\a.exe");
    assert!(path_rule(r"c:\i̇zmi̇r", MatchingStrategy::StartsWith).matches(&window));
    assert!(path_rule("İZMİR", MatchingStrategy::Contains).matches(&window));
    assert!(path_rule("i", MatchingStrategy::Contains).matches(&window));
    assert!(!path_rule("izmir", MatchingStrategy::Contains).matches(&window));
    assert!(
        exe_rule("İ.EXE", MatchingStrategy::Equals).matches(&WindowInfo::new(
            "Tool",
            "ToolWnd",
            "i\u{307}.exe",
            r"C:\a.exe"
        ))
    );
}
