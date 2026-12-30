// scripts/autostart.ps1 -EnableStartupItem puts back only what nothing newer has taken the place of since.

const SCRIPT: &str = include_str!("../../../scripts/autostart.ps1");

fn function(name: &str) -> &'static str {
    let start = SCRIPT
        .find(&format!("\nfunction {name} {{"))
        .unwrap_or_else(|| panic!("autostart.ps1 has {name}"));
    let body = &SCRIPT[start + 1..];
    &body[..body.find("\n}").expect("the function is closed")]
}

#[test]
fn a_run_value_written_again_since_is_not_overwritten_by_the_backup() {
    let body = function("Restore-RunValue");
    let read = body
        .find("Get-RunValueRaw -Name $Name")
        .expect("Restore-RunValue looks at the Run value there now");
    let write = body
        .find("$run.SetValue(")
        .expect("Restore-RunValue writes");
    assert!(
        read < write,
        "the current value is read only after the write"
    );
    assert!(
        body[read..write].contains("return $false"),
        "a newer value does not stop the write"
    );
}

#[test]
fn enable_startup_item_says_what_the_restore_did() {
    let body = function("Enable-OtherAutostart");
    assert!(
        !body.contains("[void] (Restore-RunValue"),
        "the answer of Restore-RunValue is thrown away and 'restored' is printed regardless"
    );
}

#[test]
fn a_shortcut_created_again_since_is_not_overwritten_by_the_disabled_one() {
    let body = function("Enable-OtherAutostart");
    let mv = body
        .find("Move-Item -LiteralPath $linkOff -Destination $link")
        .expect("Enable-OtherAutostart moves the shortcut back");
    assert!(
        body[..mv].contains("Test-Path -LiteralPath $link)"),
        "the old shortcut is moved back without looking for a newer one"
    );
}
