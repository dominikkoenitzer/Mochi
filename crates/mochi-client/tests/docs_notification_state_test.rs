// What docs/ipc.md and the Notification type say a subscriber gets is what
// `subscribe-pipe` can ask for: a name, and no state snapshot.
use mochi_client::Command;

#[test]
fn nothing_promises_a_state_snapshot_no_subscriber_can_ask_for() {
    let asked: Command =
        serde_json::from_str(r#"{"cmd":"subscribe-pipe","name":"bar","state":true}"#).unwrap();
    assert_eq!(
        serde_json::to_value(&asked).unwrap(),
        serde_json::json!({"cmd": "subscribe-pipe", "name": "bar"}),
        "subscribe-pipe takes a name only"
    );

    let doc = include_str!("../../../docs/ipc.md");
    let notifications = doc
        .split("## Notifications")
        .nth(1)
        .and_then(|rest| rest.split("\n## ").next())
        .expect("docs/ipc.md has a Notifications section");
    assert!(
        !notifications.contains("state snapshot"),
        "docs/ipc.md offers a state snapshot no command can ask for"
    );

    let source = include_str!("../src/notification.rs");
    assert!(
        !source.contains("when the subscriber asked for it"),
        "Notification::state says a subscriber can ask for it"
    );
}
