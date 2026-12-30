// A key taken out of mochi.json keeps the value in force until a restart, while rule lists are replaced; the reload texts say so.

use mochi_core::State;
use mochi_core::config::Config;

const TEXTS: [(&str, &str); 3] = [
    (
        "docs/configuration.md",
        include_str!("../../../docs/configuration.md"),
    ),
    (
        "site/skill/mochi/references/configuration.md",
        include_str!("../../../site/skill/mochi/references/configuration.md"),
    ),
    (
        "site/skill/mochi/SKILL.md",
        include_str!("../../../site/skill/mochi/SKILL.md"),
    ),
];

#[test]
fn a_key_taken_out_of_the_file_stays_and_a_rule_list_goes() {
    let before = Config::from_json(
        r#"{
            "float_override": true,
            "default_workspace_padding": 3,
            "focus_follows_mouse": "Mochi",
            "work_area_offset": { "left": 0, "top": 40, "right": 0, "bottom": 0 },
            "ignore_rules": [ { "kind": "Exe", "id": "made-up.exe", "matching_strategy": "Equals" } ]
        }"#,
    )
    .unwrap();
    let mut state = State::default();
    before.apply_to(&mut state);
    Config::from_json("{}").unwrap().apply_to(&mut state);

    assert!(state.float_override);
    assert_eq!(state.default_workspace_padding, 3);
    assert!(state.focus_follows_mouse.is_some());
    assert!(state.work_area_offset.is_some());
    assert!(state.rules.ignore_rules.is_empty());
}

#[test]
fn every_reload_text_says_a_removed_key_stays_until_a_restart() {
    for (name, text) in TEXTS {
        let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let sentences: Vec<&str> = flat.split(". ").collect();
        assert!(
            sentences
                .iter()
                .any(|s| s.contains("taken out of the file") && s.contains("restart")),
            "{name} does not say that a removed key stays until Mochi restarts"
        );
        assert!(
            sentences.iter().any(|s| s.contains("replaced as a whole")
                && s.contains("rule")
                && s.contains("scratchpads")
                && s.contains("app_specific_configuration_path")),
            "{name} does not say which lists a reload replaces"
        );
    }
}

#[test]
fn the_undo_step_of_the_skill_says_an_added_key_stays() {
    let skill = TEXTS[2].1;
    let undo = skill
        .lines()
        .find(|line| line.starts_with("6. To undo"))
        .expect("SKILL.md has an undo step");
    assert!(undo.contains("restart"), "{undo}");
}
