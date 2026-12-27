// A list where an object belongs is refused, not read by position.
use mochi_core::config::Config;
use mochi_core::rules::{ApplicationRules, load_app_specific_configuration};

fn refused_on_line_two(text: &str) {
    match Config::from_json(text) {
        Err(error) => {
            let error = error.to_string();
            assert!(
                error.contains("invalid type: a list, expected an object at line 2 column "),
                "{text}: {error}"
            );
        }
        Ok(_) => panic!("{text}: taken"),
    }
}

#[test]
fn border_colours() {
    refused_on_line_two("{\"border_colours\":\n  []}");
}

#[test]
fn animation() {
    refused_on_line_two("{\"animation\":\n  [true, 1]}");
}

#[test]
fn stackbar() {
    refused_on_line_two("{\"stackbar\":\n  []}");
}

#[test]
fn stackbar_tabs() {
    refused_on_line_two("{\"stackbar\":{\"tabs\":\n  []}}");
}

#[test]
fn monitor() {
    refused_on_line_two("{\"monitors\":[\n  []]}");
}

#[test]
fn workspace() {
    refused_on_line_two("{\"monitors\":[{\"workspaces\":[\n  [\"a\"]]}]}");
}

#[test]
fn scratchpad() {
    refused_on_line_two("{\"scratchpads\":[\n  [\"a\", {\"kind\":\"Exe\",\"id\":\"a.exe\"}]]}");
}

#[test]
fn offset() {
    refused_on_line_two("{\"work_area_offset\":\n  [1, 2, 3, 4]}");
}

#[test]
fn rect() {
    refused_on_line_two("{\"monitor_index_preferences\":{\"0\":\n  [0, 0, 1, 1]}}");
}

#[test]
fn rule_condition() {
    refused_on_line_two("{\"ignore_rules\":[[\n  [\"Exe\", \"a.exe\"]]]}");
}

#[test]
fn older_application_entry() {
    let text = "[\n  [\"a\", {\"kind\":\"Exe\",\"id\":\"a.exe\"}]]";
    assert!(
        load_app_specific_configuration(text).is_err(),
        "{text}: taken"
    );
}

#[test]
fn application_rules() {
    assert!(serde_json::from_str::<ApplicationRules>("[]").is_err());
    assert!(serde_json::from_str::<ApplicationRules>("{}").is_ok());
}
