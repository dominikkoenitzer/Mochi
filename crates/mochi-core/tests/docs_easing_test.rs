// The easing list in docs/configuration.md names every style the file accepts.
use mochi_core::animation::AnimationStyle;

#[test]
fn the_configuration_doc_lists_every_easing_style() {
    let doc = include_str!("../../../docs/configuration.md");
    let section = doc
        .split("## Easing styles")
        .nth(1)
        .and_then(|rest| rest.split("\n## ").next())
        .expect("docs/configuration.md has an Easing styles section");
    let missing: Vec<String> = AnimationStyle::ALL
        .iter()
        .map(|style| format!("`{style:?}`"))
        .filter(|name| !section.contains(name.as_str()))
        .collect();
    assert!(
        missing.is_empty(),
        "not in the Easing styles section: {missing:?}"
    );
}
