// A broken rule in an applications file is reported on its own line, as one in the config is.
use mochi_core::rules::load_app_specific_configuration;

fn error(text: &str) -> String {
    load_app_specific_configuration(text)
        .unwrap_err()
        .to_string()
}

#[test]
fn a_rule_with_an_unknown_kind_is_reported_on_its_own_line() {
    let e = error(
        "{\n  \"Example\": {\n    \"floating\": [\n      { \"kind\": \"Exe\", \"id\": \"a.exe\" },\n      { \"kind\": \"Exee\", \"id\": \"b.exe\" }\n    ]\n  }\n}",
    );
    assert!(e.contains("line 5") && e.contains("Exee"), "{e}");
}

#[test]
fn a_list_of_the_wrong_type_is_reported_on_its_line() {
    let e = error("{\n  \"Example\": {\n    \"floating\": \"x\"\n  }\n}");
    assert!(e.contains("expected a list") && e.contains("line 3"), "{e}");
}

#[test]
fn a_wrong_rule_is_reported_after_values_that_are_skipped() {
    let e = error(
        "{\n  \"$schema\": [\"x\"],\n  \"Skipped\": 5,\n  \"Example\": {\n    \"ignore\": [ 5 ]\n  }\n}",
    );
    assert!(e.contains("rule object") && e.contains("line 5"), "{e}");
}

#[test]
fn an_entry_of_the_older_shape_without_its_identifier_is_reported_on_its_line() {
    let e = error(
        "[\n  { \"name\": \"a\", \"identifier\": { \"kind\": \"Exe\", \"id\": \"a.exe\" } },\n  { \"name\": \"b\" }\n]",
    );
    assert!(e.contains("`identifier`") && e.contains("line 3"), "{e}");
}

#[test]
fn an_unknown_option_of_the_older_shape_is_reported_on_its_line() {
    let e = error(
        "[\n  {\n    \"identifier\": { \"kind\": \"Exe\", \"id\": \"a.exe\" },\n    \"options\": [\"nope\"]\n  }\n]",
    );
    assert!(e.contains("`nope`") && e.contains("line 4"), "{e}");
}
