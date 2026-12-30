// The UWP paragraph of docs/configuration.md names only ids that a default `Exe` rule matches against Calculator.
use mochi_core::rules::{ApplicationIdentifier, MatchingRule, WindowInfo};

#[test]
fn every_id_the_uwp_paragraph_names_matches_the_calculator_window() {
    let doc = include_str!("../../../docs/configuration.md");
    let start = doc
        .find("A UWP window is hosted by")
        .expect("docs/configuration.md has the UWP paragraph");
    let paragraph = doc[start..].split("\n\n").next().unwrap_or_default();
    // The exe Mochi reports for Calculator, as read_window finds it.
    let calculator = WindowInfo::new(
        "Calculator",
        "ApplicationFrameWindow",
        "CalculatorApp.exe",
        r"C:\Program Files\WindowsApps\Calculator\CalculatorApp.exe",
    );
    let ids: Vec<&str> = paragraph
        .split('`')
        .skip(1)
        .step_by(2)
        .filter(|id| !["ApplicationFrameHost.exe", "Exe"].contains(id))
        .collect();
    assert!(!ids.is_empty(), "the paragraph names an id: {paragraph}");
    for id in ids {
        let rule: MatchingRule =
            serde_json::from_value(serde_json::json!({ "kind": "Exe", "id": id })).unwrap();
        assert_eq!(rule.conditions()[0].kind, ApplicationIdentifier::Exe);
        assert!(
            rule.matches(&calculator),
            "`{id}` does not match CalculatorApp.exe"
        );
    }
}
