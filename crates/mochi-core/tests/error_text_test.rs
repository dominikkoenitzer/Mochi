// An echoed word stays on one line, and a file of the wrong kind names where it starts.
use mochi_core::config::Config;
use mochi_core::rules::load_app_specific_configuration;

fn config_error(text: &str) -> String {
    Config::from_json(text).unwrap_err().to_string()
}

fn rules_error(text: &str) -> String {
    load_app_specific_configuration(text)
        .unwrap_err()
        .to_string()
}

fn one_line(error: &str, echoed: &str) {
    assert!(!error.contains('\n') && !error.contains('\r'), "{error:?}");
    assert!(error.contains(echoed), "{error:?}");
}

#[test]
fn an_unknown_word_with_a_line_break_in_the_config_stays_on_one_line() {
    one_line(
        &config_error(r#"{"window_hiding_behaviour": "Clo\nak"}"#),
        r"unknown variant `Clo\nak`",
    );
    one_line(
        &config_error(r#"{"ignore_rules": [{"kind": "Ex\r\ne", "id": "a"}]}"#),
        r"unknown variant `Ex\r\ne`",
    );
}

#[test]
fn an_unknown_word_with_a_line_break_in_the_applications_file_stays_on_one_line() {
    one_line(
        &rules_error(r#"{"app": {"ignore": [{"kind": "Ex\ne", "id": "a"}]}}"#),
        r"unknown variant `Ex\ne`",
    );
    one_line(
        &rules_error(r#"[{"identifier": {"kind": "Exe", "id": "a"}, "options": ["fo\nrce"]}]"#),
        r"unknown variant `fo\nrce`",
    );
}

#[test]
fn a_config_that_is_not_an_object_names_where_it_starts() {
    for (text, end) in [
        ("[]", "this one is a list at line 1 column 1"),
        ("\n\n  [1]", "this one is a list at line 3 column 3"),
        (
            "\u{feff}\r\n \"x\"",
            "this one is a string at line 2 column 2",
        ),
        ("  7", "this one is a number at line 1 column 3"),
        ("null", "this one is null at line 1 column 1"),
    ] {
        let error = config_error(text);
        assert!(
            error.starts_with("invalid json: a configuration file has to be a JSON object, ")
                && error.ends_with(end),
            "{text:?}: {error}"
        );
    }
}

#[test]
fn an_applications_file_of_neither_shape_names_where_it_starts() {
    for (text, place) in [
        ("7", "at line 1 column 1"),
        ("\n\n \"x\"", "at line 3 column 2"),
        ("\u{feff}\n\ttrue", "at line 2 column 2"),
        ("  [5, 6]", "at line 1 column 3"),
    ] {
        let error = rules_error(text);
        assert_eq!(
            error,
            format!(
                "invalid json: expected an object of applications, or the older list of application entries {place}"
            ),
            "{text:?}"
        );
    }
}
