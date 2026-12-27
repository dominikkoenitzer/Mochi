// An invalid regular expression is refused in one line: the pattern as written, then the complaint.
use mochi_core::rules::{ApplicationIdentifier, IdWithIdentifier, MatchingStrategy};

fn refused(pattern: &str) -> String {
    IdWithIdentifier::new(
        ApplicationIdentifier::Title,
        pattern,
        MatchingStrategy::Regex,
    )
    .validate()
    .unwrap_err()
    .to_string()
}

#[test]
fn an_unclosed_group_is_one_line() {
    assert_eq!(
        refused("(unclosed"),
        r#"invalid regular expression "(unclosed": unclosed group"#
    );
}

#[test]
fn a_pattern_with_a_line_break_is_one_line() {
    let error = refused("a\n(b");
    assert!(!error.contains('\n'), "{error:?}");
    assert_eq!(
        error,
        r#"invalid regular expression "a\n(b": unclosed group"#
    );
}

#[test]
fn a_pattern_too_big_is_one_line_as_before() {
    let error = refused("a{1000}{1000}{1000}");
    assert!(!error.contains('\n'), "{error:?}");
    assert!(error.contains("size limit"), "{error:?}");
}
