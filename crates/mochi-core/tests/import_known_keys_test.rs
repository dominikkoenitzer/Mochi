// scripts/import-config.ps1 names every top-level key Config reads, aliases included, and no other.
use std::collections::BTreeSet;

use mochi_core::config::Config;

fn script_known_keys() -> BTreeSet<String> {
    let script = include_str!("../../../scripts/import-config.ps1");
    let start = script
        .find("$script:KnownKeys = @(")
        .expect("import-config.ps1 has $script:KnownKeys");
    let list = &script[start..];
    let list = &list[..list.find("\n)").expect("the list is closed")];
    list.split('\'')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect()
}

#[test]
fn the_import_script_knows_every_key_mochi_reads() {
    let known = script_known_keys();
    let serde_json::Value::Object(fields) = serde_json::to_value(Config::default()).unwrap() else {
        panic!("Config serialises to an object");
    };
    let mut read: BTreeSet<String> = fields.keys().cloned().collect();
    // The spelling a migrated file uses for layered_whitelist.
    read.insert("layered_applications".to_owned());
    // Not a setting, but the one key the script rewrites.
    read.insert("$schema".to_owned());

    let missing: Vec<_> = read.difference(&known).collect();
    assert!(
        missing.is_empty(),
        "read by Mochi but reported as not read: {missing:?}"
    );
    let extra: Vec<_> = known.difference(&read).collect();
    assert!(
        extra.is_empty(),
        "named as read but Config has no such key: {extra:?}"
    );
}

#[test]
fn layered_applications_is_read_as_layered_whitelist() {
    let config = Config::from_json(r#"{ "layered_applications": [] }"#).unwrap();
    assert_eq!(config.layered_whitelist, Some(Vec::new()));
}
