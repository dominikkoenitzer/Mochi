// Nine workspaces is what Mochi makes on demand; a longer `workspaces` list in the file gives a monitor more, and the word list says so.

use mochi_core::config::Config;
use mochi_core::{Monitor, Rect, State};

#[test]
fn a_tenth_configured_workspace_can_be_focused() {
    let entries = [r#"{ "layout": "BSP" }"#; 12].join(", ");
    let config = Config::from_json(&format!(
        r#"{{ "monitors": [ {{ "workspaces": [ {entries} ] }} ] }}"#
    ))
    .unwrap();
    let mut state = State::new();
    state.add_monitor(Monitor::new(
        1,
        Rect::new(0, 0, 1920, 1080),
        Rect::new(0, 0, 1920, 1040),
    ));
    config.apply_to(&mut state);

    assert!(state.check_workspace_idx_on(0, 11).is_ok());
    state.focus_workspace(9).unwrap();
    assert!(state.check_workspace_idx_on(0, 12).is_err());
}

#[test]
fn the_word_list_names_nine_as_made_on_demand() {
    let doc = include_str!("../../../docs/configuration.md");
    let row = doc
        .lines()
        .find(|line| line.starts_with("| workspace |"))
        .expect("docs/configuration.md defines workspace");
    assert!(row.contains("on demand"), "{row}");
    assert!(row.contains("`workspaces`"), "{row}");
}
