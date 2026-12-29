// No code reads the Windows focus setting: both values of focus_follows_mouse run Mochi's own tracker.

#[test]
fn no_text_says_the_windows_setting_does_the_focusing() {
    let texts = [
        (
            "docs/configuration.md",
            include_str!("../../../docs/configuration.md"),
        ),
        (
            "site/skill/mochi/references/configuration.md",
            include_str!("../../../site/skill/mochi/references/configuration.md"),
        ),
        ("schema.json", include_str!("../../../schema.json")),
    ];
    for (name, text) in texts {
        for line in text.lines().filter(|line| line.contains("Windows")) {
            assert!(
                !line.contains("accessibility setting") && !line.contains("by the Windows setting"),
                "{name}: {line}"
            );
        }
    }
}
