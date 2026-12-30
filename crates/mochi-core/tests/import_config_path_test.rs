// scripts/import-config.ps1 looks for the application rules file under every variable spelling the daemon's expand_env reads.

const SCRIPT: &str = include_str!("../../../scripts/import-config.ps1");

fn convert_config() -> &'static str {
    let start = SCRIPT
        .find("\nfunction Convert-Config {")
        .expect("import-config.ps1 has Convert-Config");
    let body = &SCRIPT[start + 1..];
    &body[..body.find("\n}").expect("the function is closed")]
}

#[test]
fn every_dollar_spelling_of_a_variable_is_expanded() {
    let body = convert_config();
    let call = body
        .find("[regex]::Replace(\"$asc\", '")
        .expect("the $ spellings are expanded with one pattern");
    let pattern = body[call..].split('\'').nth(1).unwrap();
    let pattern = regex::Regex::new(&format!("^(?:{pattern})$")).unwrap();
    for (raw, name) in [
        ("$Env:USERPROFILE", "USERPROFILE"),
        ("$env:USERPROFILE", "USERPROFILE"),
        ("$ENV:USERPROFILE", "USERPROFILE"),
        ("$eNv:USERPROFILE", "USERPROFILE"),
        ("$USERPROFILE", "USERPROFILE"),
        ("$Env:APPDATA", "APPDATA"),
        ("$LOCAL_APP_DATA2", "LOCAL_APP_DATA2"),
    ] {
        let captures = pattern
            .captures(raw)
            .unwrap_or_else(|| panic!("{raw} is not expanded"));
        assert_eq!(&captures[1], name, "for {raw}");
    }
}

#[test]
fn percent_spellings_are_expanded_before_the_file_is_looked_for() {
    let body = convert_config();
    let percent = body
        .find("[Environment]::ExpandEnvironmentVariables(")
        .expect("%NAME% is expanded");
    let test = body.find("Test-Path -LiteralPath $expanded").unwrap();
    assert!(percent < test);
}

#[test]
fn a_null_or_empty_path_is_not_handed_to_test_path() {
    // Windows PowerShell 5.1 stops the whole import when Test-Path gets an empty string.
    let body = convert_config();
    assert!(
        body.contains("if ($expanded -and (Test-Path -LiteralPath $expanded))"),
        "an empty path reaches Test-Path"
    );
}
