// The easing styles docs/configuration.md says `mochic animation-style` takes
// are the ones it takes.
use mochi_client::AnimationStyle;

/// `ease-in-out-cubic` as the file spells it, `EaseInOutCubic`.
fn pascal(kebab: &str) -> String {
    kebab
        .split('-')
        .map(|word| {
            let mut letters = word.chars();
            letters.next().map_or_else(String::new, |first| {
                first.to_ascii_uppercase().to_string() + letters.as_str()
            })
        })
        .collect()
}

#[test]
fn the_configuration_doc_names_the_easing_styles_the_command_line_takes() {
    let doc = include_str!("../../../docs/configuration.md");
    let section = doc
        .split("## Easing styles")
        .nth(1)
        .and_then(|rest| rest.split("\n## ").next())
        .expect("docs/configuration.md has an Easing styles section");
    let listed = section
        .split("also work with `mochic animation-style`")
        .next()
        .filter(|before| before.len() < section.len())
        .expect("the Easing styles section says which styles the command line takes");
    let mut documented: Vec<String> = listed
        .split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect();
    let mut taken: Vec<String> = AnimationStyle::ALL
        .iter()
        .map(|style| pascal(style.as_str()))
        .collect();
    documented.sort();
    taken.sort();
    assert_eq!(documented, taken);
}
