// A rule written as an empty list matches no window, so it is reported like an empty id.
use mochi_core::config::Config;
use mochi_core::rules::load_app_specific_configuration;

#[test]
fn an_empty_list_in_mochi_json_is_reported_and_dropped() {
    let config = Config::from_json(
        r#"{
  "ignore_rules": [[], { "kind": "Exe", "id": "game.exe", "matching_strategy": "Equals" }],
  "manage_rules": [[], []]
}"#,
    )
    .unwrap();
    let mut sets = config.rule_sets();
    assert_eq!(sets.validate().len(), 3, "{:?}", sets.validate());
    assert_eq!(sets.drop_invalid().len(), 3);
    assert_eq!(sets.ignore_rules.len(), 1, "the real rule stays");
    assert!(sets.manage_rules.is_empty());
    assert!(
        sets.validate().is_empty(),
        "nothing left to report a second time"
    );
}

#[test]
fn an_empty_list_in_the_community_file_is_reported() {
    let sets = load_app_specific_configuration(r#"{ "Game": { "floating": [[]], "ignore": [] } }"#)
        .unwrap();
    assert_eq!(sets.validate().len(), 1, "{:?}", sets.validate());
}

#[test]
fn a_scratchpad_matching_an_empty_list_is_reported() {
    let config =
        Config::from_json(r#"{ "scratchpads": [{ "name": "term", "match": [] }] }"#).unwrap();
    let pads = config.scratchpads.unwrap();
    assert!(pads[0].validate().is_err());
}
